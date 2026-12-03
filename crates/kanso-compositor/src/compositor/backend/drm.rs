use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use input::{Device as LibinputDevice, DeviceCapability, Libinput};
use kanso_config::{HardwareConfig, InputConfig, ValidatedConfig};
use kanso_core::{
    is_internal_connector_name, ConnectorSnapshot, OutputLayoutDecision, OutputPolicyEngine,
    PowerEvent,
};
use kanso_ipc::Event;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::drm::compositor::RenderFrameError;
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{
    DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmEventMetadata, DrmEventTime, DrmNode, NodeType,
};
use smithay::backend::egl::{self, context::ContextPriority, EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::input::InputEvent;
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::damage::Error as OutputDamageTrackerError;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::multigpu::{gbm::GbmGlesBackend, GpuManager, MultiRenderer};
use smithay::backend::renderer::{ImportDma, ImportEgl, ImportMemWl};
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent};
use smithay::backend::SwapBuffersError;
use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::desktop::{layer_map_for_output, Space, Window};
use smithay::input::keyboard::LedState;
use smithay::input::pointer::CursorImageStatus;
use smithay::output::{Mode as WlMode, Output, Scale};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, LoopHandle, RegistrationToken};
use smithay::reexports::drm::control::{connector, crtc, ModeTypeFlags};
use smithay::reexports::drm::Device as _;
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{DeviceFd, IsAlive, Monotonic, Scale as UtilScale, Time, Transform};
use smithay::wayland::dmabuf::{
    DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::drm_syncobj::{supports_syncobj_eventfd, DrmSyncobjHandler, DrmSyncobjState};
use smithay::wayland::presentation::Refresh;
use smithay_drm_extras::drm_scanner::{DrmScanEvent, DrmScanner};
use tracing::{debug, error, info, warn};

use super::{compute_frame_flags, BackendOps};
use crate::compositor::input::apply_libinput_config;
use crate::compositor::render::{
    collect_output_elements, collect_pointer_and_dnd_elements_with_cache, post_repaint_output,
    take_output_presentation_feedback, CursorCache, KansoRenderElements,
};
use crate::compositor::screencopy::{fail_frames, fulfill_screencopy_frames_with_cache};
use crate::compositor::state::{build_output_from_snapshot, KansoState, ManagedOutput};
use crate::compositor::util::convert_scale_rules;

const MAX_CONSECUTIVE_RENDER_ERRORS: u32 = 20;
const ERROR_RECOVERY_DELAY: Duration = Duration::from_millis(100);

const SUPPORTED_FORMATS: &[Fourcc] = &[
    Fourcc::Abgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Abgr8888,
    Fourcc::Argb8888,
];

type DrmRenderer<'a> = MultiRenderer<
    'a,
    'a,
    GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
    GbmGlesBackend<GlesRenderer, DrmDeviceFd>,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputDrmKey {
    device_id: DrmNode,
    crtc: crtc::Handle,
}

struct SurfaceData {
    render_node: Option<DrmNode>,
    output: Output,
    drm_output: DrmOutput<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        Option<OutputPresentationFeedback>,
        DrmDeviceFd,
    >,
    #[allow(dead_code)]
    last_presentation_time: Option<Time<Monotonic>>,
    vblank_throttle_timer: Option<RegistrationToken>,
    waiting_for_vblank: bool,
    render_scheduled: bool,
    redraw_pending: bool,
    consecutive_errors: u32,
}

struct DeviceBackendData {
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    drm_output_manager: DrmOutputManager<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        Option<OutputPresentationFeedback>,
        DrmDeviceFd,
    >,
    drm_scanner: DrmScanner,
    render_node: Option<DrmNode>,
    registration_token: RegistrationToken,
}

pub struct DrmBackend {
    pub session: LibSeatSession,
    dh: DisplayHandle,
    loop_handle: LoopHandle<'static, KansoState<DrmBackend>>,
    primary_gpu: DrmNode,
    gpus: GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    backends: HashMap<DrmNode, DeviceBackendData>,
    dmabuf_state: Option<(DmabufState, DmabufGlobal)>,
    syncobj_state: Option<DrmSyncobjState>,
    hardware_cfg: HardwareConfig,
    cursor_cache: CursorCache,
    keyboards: Vec<LibinputDevice>,
    input_devices: Vec<LibinputDevice>,
}

impl DrmBackend {
    fn schedule_render(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(dev) = self.backends.get_mut(&node) else {
            return;
        };
        let Some(surface) = dev.surfaces.get_mut(&crtc) else {
            return;
        };

        surface.redraw_pending = true;
        if surface.waiting_for_vblank || surface.render_scheduled {
            return;
        }

        if let Some(tok) = surface.vblank_throttle_timer.take() {
            self.loop_handle.remove(tok);
        }
        surface.render_scheduled = true;
        match self
            .loop_handle
            .insert_source(Timer::immediate(), move |_, _, state| {
                state.drm_render_surface(node, crtc, state.clock.now());
                TimeoutAction::Drop
            }) {
            Ok(tok) => {
                surface.vblank_throttle_timer = Some(tok);
            }
            Err(err) => {
                surface.render_scheduled = false;
                warn!(?node, ?crtc, error = %err, "failed scheduling immediate DRM render");
            }
        }
    }

    fn schedule_render_all(&mut self) {
        let keys: Vec<(DrmNode, crtc::Handle)> = self
            .backends
            .iter()
            .flat_map(|(&node, dev)| dev.surfaces.keys().map(move |&crtc| (node, crtc)))
            .collect();
        for (node, crtc) in keys {
            self.schedule_render(node, crtc);
        }
    }
}

fn schedule_error_recovery(
    surface: &mut SurfaceData,
    loop_handle: &LoopHandle<'static, KansoState<DrmBackend>>,
    node: DrmNode,
    crtc: crtc::Handle,
) {
    if surface.consecutive_errors >= MAX_CONSECUTIVE_RENDER_ERRORS {
        warn!(
            ?node,
            ?crtc,
            errors = surface.consecutive_errors,
            "DRM render error recovery limit reached; waiting for next redraw event"
        );
        return;
    }
    surface.consecutive_errors += 1;
    if let Some(tok) = surface.vblank_throttle_timer.take() {
        loop_handle.remove(tok);
    }
    surface.render_scheduled = true;
    match loop_handle.insert_source(
        Timer::from_duration(ERROR_RECOVERY_DELAY),
        move |_, _, state| {
            state.drm_render_surface(node, crtc, state.clock.now());
            TimeoutAction::Drop
        },
    ) {
        Ok(tok) => {
            surface.vblank_throttle_timer = Some(tok);
        }
        Err(err) => {
            surface.render_scheduled = false;
            warn!(?node, ?crtc, error = %err, "failed scheduling DRM error recovery timer");
        }
    }
}

impl BackendOps for DrmBackend {
    const HAS_RELATIVE_MOTION: bool = true;
    const HAS_GESTURES: bool = true;

    fn seat_name(&self) -> String {
        self.session.seat()
    }

    fn set_dpms(&mut self, outputs: &mut [ManagedOutput], enabled: bool) {
        for mo in outputs {
            mo.dpms_on = enabled;
            if let Some(key) = mo.output.user_data().get::<OutputDrmKey>().copied() {
                if let Some(dev) = self.backends.get_mut(&key.device_id) {
                    if let Some(surface) = dev.surfaces.get_mut(&key.crtc) {
                        if let Some(tok) = surface.vblank_throttle_timer.take() {
                            self.loop_handle.remove(tok);
                        }
                        surface.render_scheduled = false;
                        surface.waiting_for_vblank = false;
                        surface.consecutive_errors = 0;
                        if !enabled {
                            surface.redraw_pending = false;
                            // Clear DRM CRTC state without unmapping Output or removing wl_output.
                            let _ = surface.drm_output.with_compositor(|c| c.clear());
                        } else {
                            surface.drm_output.reset_buffers();
                            surface.redraw_pending = true;
                        }
                    }
                }
            }
        }
        if enabled {
            self.schedule_render_all();
        }
    }

    fn apply_output_layout(
        &mut self,
        outputs: &mut [ManagedOutput],
        decisions: &[OutputLayoutDecision],
        space: &mut Space<Window>,
    ) {
        let mut reenabled: Vec<(DrmNode, crtc::Handle)> = Vec::new();

        for (mo, decision) in outputs.iter_mut().zip(decisions.iter()) {
            let was_enabled = mo.enabled;
            mo.enabled = decision.enabled;
            let pos = (decision.logical_x, decision.logical_y).into();
            mo.output.change_current_state(
                None,
                None,
                Some(Scale::Fractional(decision.scale)),
                Some(pos),
            );
            if decision.enabled {
                if mo.global.is_none() {
                    let global = mo.output.create_global::<KansoState<DrmBackend>>(&self.dh);
                    mo.global = Some(global);
                }
                space.map_output(&mo.output, pos);
                if !was_enabled {
                    if let Some(key) = mo.output.user_data().get::<OutputDrmKey>().copied() {
                        if let Some(dev) = self.backends.get_mut(&key.device_id) {
                            if let Some(surface) = dev.surfaces.get_mut(&key.crtc) {
                                if let Some(tok) = surface.vblank_throttle_timer.take() {
                                    self.loop_handle.remove(tok);
                                }
                                surface.render_scheduled = false;
                                surface.waiting_for_vblank = false;
                                surface.consecutive_errors = 0;
                                surface.drm_output.reset_buffers();
                                reenabled.push((key.device_id, key.crtc));
                            }
                        }
                    }
                }
            } else {
                space.unmap_output(&mo.output);
                if let Some(global) = mo.global.take() {
                    self.dh.remove_global::<KansoState<DrmBackend>>(global);
                }
                if let Some(key) = mo.output.user_data().get::<OutputDrmKey>().copied() {
                    if let Some(dev) = self.backends.get_mut(&key.device_id) {
                        if let Some(surface) = dev.surfaces.get_mut(&key.crtc) {
                            if let Some(tok) = surface.vblank_throttle_timer.take() {
                                self.loop_handle.remove(tok);
                            }
                            surface.waiting_for_vblank = false;
                            surface.render_scheduled = false;
                            surface.redraw_pending = false;
                            let _ = surface.drm_output.with_compositor(|c| c.clear());
                        }
                    }
                }
            }
        }

        for (node, crtc) in reenabled {
            self.schedule_render(node, crtc);
        }
    }

    fn reset_buffers(&mut self, output: &Output) {
        if let Some(key) = output.user_data().get::<OutputDrmKey>().copied() {
            if let Some(dev) = self.backends.get_mut(&key.device_id) {
                if let Some(surface) = dev.surfaces.get_mut(&key.crtc) {
                    surface.drm_output.reset_buffers();
                }
            }
        }
    }

    fn early_import(&mut self, surface: &WlSurface) {
        if let Err(err) = self.gpus.early_import(self.primary_gpu, surface) {
            debug!(error = %err, "early dmabuf import skipped");
        }
    }

    fn update_led_state(&mut self, led_state: LedState) {
        for kb in &mut self.keyboards {
            kb.led_update(led_state.into());
        }
    }

    fn request_redraw(&mut self) {
        self.schedule_render_all();
    }

    fn change_vt(&mut self, vt: i32) {
        if let Err(err) = self.session.change_vt(vt) {
            warn!(vt, error = %err, "VT switch failed");
        }
    }

    fn reapply_libinput_config(&mut self, input_cfg: &InputConfig) {
        for dev in &mut self.input_devices {
            apply_libinput_config(dev, input_cfg);
        }
    }
}

impl DmabufHandler for KansoState<DrmBackend> {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        if let Some((ref mut state, _)) = self.backend.dmabuf_state {
            return state;
        }
        // Unreachable in normal flow because dmabuf global is created only when `dmabuf_state` is Some.
        unreachable!("DmabufHandler called without initialized DmabufState")
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let ok = self
            .backend
            .gpus
            .single_renderer(&self.backend.primary_gpu)
            .and_then(|mut renderer| renderer.import_dmabuf(&dmabuf, None))
            .is_ok();
        if ok {
            if dmabuf.node().is_none() {
                dmabuf.set_node(self.backend.primary_gpu);
            }
            let _ = notifier.successful::<KansoState<DrmBackend>>();
        } else {
            notifier.failed();
        }
    }
}

impl DrmSyncobjHandler for KansoState<DrmBackend> {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.backend.syncobj_state.as_mut()
    }
}

fn expand_configured_drm_paths(entries: &[String]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let direct = PathBuf::from(trimmed);
        if direct.exists() || !trimmed.contains(':') {
            paths.push(direct);
        } else {
            for part in trimmed.split(':') {
                let p = part.trim();
                if !p.is_empty() {
                    paths.push(PathBuf::from(p));
                }
            }
        }
    }

    let mut canonical_paths = Vec::new();
    for p in paths {
        let resolved = std::fs::canonicalize(&p).unwrap_or(p);
        if !canonical_paths.contains(&resolved) {
            canonical_paths.push(resolved);
        }
    }
    canonical_paths
}

fn select_primary_gpu(configured_paths: &[PathBuf], seat: &str) -> Result<DrmNode> {
    for path in configured_paths {
        if let Ok(node) = DrmNode::from_path(path) {
            if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
                return Ok(render);
            }
            return Ok(node);
        }
    }

    if let Ok(Some(primary_path)) = primary_gpu(seat) {
        if let Ok(node) = DrmNode::from_path(primary_path) {
            if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
                return Ok(render);
            }
            return Ok(node);
        }
    }

    if let Ok(gpus) = all_gpus(seat) {
        for path in gpus {
            if let Ok(node) = DrmNode::from_path(path) {
                if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
                    return Ok(render);
                }
                return Ok(node);
            }
        }
    }

    Err(anyhow!("no usable DRM/KMS GPU devices found"))
}

pub fn run(
    config: ValidatedConfig,
    config_path: Option<PathBuf>,
    exit_after_ms: Option<u64>,
) -> Result<()> {
    let mut event_loop: EventLoop<'static, KansoState<DrmBackend>> =
        EventLoop::try_new().map_err(|err| anyhow!("failed creating calloop event loop: {err}"))?;
    let display: Display<KansoState<DrmBackend>> =
        Display::new().map_err(|err| anyhow!("failed creating Wayland display: {err}"))?;
    let mut display_handle = display.handle();

    let (session, session_notifier) = LibSeatSession::new()
        .map_err(|err| anyhow!("failed initializing libseat session: {err}"))?;
    let seat_name = session.seat();

    let configured_paths = expand_configured_drm_paths(&config.config.hardware.drm_devices);
    let primary_gpu_node = select_primary_gpu(&configured_paths, &seat_name)?;
    info!(primary_gpu = %primary_gpu_node, "selected primary DRM GPU");

    let gpus = GpuManager::new(GbmGlesBackend::with_factory(|egl_display| {
        let context = EGLContext::new_with_priority(egl_display, ContextPriority::RealTime)?;
        let capabilities = unsafe { GlesRenderer::supported_capabilities(&context)? };
        Ok(unsafe { GlesRenderer::with_capabilities(context, capabilities)? })
    }))
    .map_err(|err| anyhow!("failed creating MultiRenderer GpuManager: {err}"))?;

    let cursor_cache = CursorCache::new(
        &config.config.general.cursor_theme,
        config.config.general.cursor_size,
    );
    let hardware_cfg = config.config.hardware.clone();
    let input_cfg = config.config.input.clone();

    let backend_data = DrmBackend {
        session: session.clone(),
        dh: display_handle.clone(),
        loop_handle: event_loop.handle(),
        primary_gpu: primary_gpu_node,
        gpus,
        backends: HashMap::new(),
        dmabuf_state: None,
        syncobj_state: None,
        hardware_cfg,
        cursor_cache,
        keyboards: Vec::new(),
        input_devices: Vec::new(),
    };

    let mut state = KansoState::init(
        display,
        event_loop.handle(),
        backend_data,
        config,
        config_path,
        true,
        true,
    )
    .map_err(|msg| anyhow!("{msg}"))?;

    let udev_backend = UdevBackend::new(&seat_name)
        .map_err(|err| anyhow!("failed initializing udev backend: {err}"))?;

    let mut libinput_context =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.into());
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|_| anyhow!("failed assigning seat to libinput"))?;
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    event_loop
        .handle()
        .insert_source(libinput_backend, move |mut event, _, data| {
            match &mut event {
                InputEvent::DeviceAdded { device } => {
                    let cfg = data.config.config.input.clone();
                    apply_libinput_config(device, &cfg);
                    if device.has_capability(DeviceCapability::Keyboard) {
                        if let Some(led) = data.seat.get_keyboard().map(|k| k.led_state()) {
                            device.led_update(led.into());
                        }
                        data.backend.keyboards.push(device.clone());
                    }
                    data.backend.input_devices.push(device.clone());
                }
                InputEvent::DeviceRemoved { device } => {
                    data.backend.keyboards.retain(|d| d != device);
                    data.backend.input_devices.retain(|d| d != device);
                }
                _ => {}
            }
            data.process_input_event(event);
        })
        .map_err(|err| anyhow!("failed inserting libinput event source: {err}"))?;

    event_loop
        .handle()
        .insert_source(session_notifier, move |event, _, data| match event {
            SessionEvent::PauseSession => {
                libinput_context.suspend();
                info!("session paused");
                for dev in data.backend.backends.values_mut() {
                    dev.drm_output_manager.pause();
                }
            }
            SessionEvent::ActivateSession => {
                info!("session activated");
                if let Err(err) = libinput_context.resume() {
                    warn!(error = ?err, "failed resuming libinput context");
                }
                let loop_h = data.handle.clone();
                for dev in data.backend.backends.values_mut() {
                    if let Err(err) = dev.drm_output_manager.lock().activate(false) {
                        warn!(error = %err, "failed activating DRM device");
                    }
                    for surface in dev.surfaces.values_mut() {
                        if let Some(tok) = surface.vblank_throttle_timer.take() {
                            loop_h.remove(tok);
                        }
                        surface.waiting_for_vblank = false;
                        surface.render_scheduled = false;
                        surface.consecutive_errors = 0;
                        surface.drm_output.reset_buffers();
                    }
                }
                data.backend.schedule_render_all();
            }
        })
        .map_err(|err| anyhow!("failed inserting libseat notifier source: {err}"))?;

    // Initialize DRM devices respecting `[hardware].drm_devices` priority order first.
    let udev_devices: Vec<(u64, PathBuf)> = udev_backend
        .device_list()
        .map(|(id, p)| (id, p.to_path_buf()))
        .collect();
    let mut initialized_nodes = Vec::new();

    for cfg_path in &configured_paths {
        if let Ok(node) = DrmNode::from_path(cfg_path) {
            if !initialized_nodes.contains(&node) {
                if let Err(err) = state.drm_device_added(node, cfg_path) {
                    warn!(path = %cfg_path.display(), error = %err, "skipping configured DRM device");
                } else {
                    initialized_nodes.push(node);
                }
            }
        }
    }

    let primary_card_node = primary_gpu_node
        .node_with_type(NodeType::Primary)
        .and_then(Result::ok);
    if let Some((dev_id, path)) = udev_devices.iter().find(|(dev_id, _)| {
        primary_card_node.is_some_and(|p| p.dev_id() == *dev_id)
            || primary_gpu_node.dev_id() == *dev_id
    }) {
        if let Ok(node) = DrmNode::from_dev_id(*dev_id) {
            if !initialized_nodes.contains(&node) {
                if let Err(err) = state.drm_device_added(node, path) {
                    warn!(error = %err, "failed initializing primary udev DRM device");
                } else {
                    initialized_nodes.push(node);
                }
            }
        }
    }

    for (dev_id, path) in &udev_devices {
        if let Ok(node) = DrmNode::from_dev_id(*dev_id) {
            if !initialized_nodes.contains(&node) {
                if let Err(err) = state.drm_device_added(node, path) {
                    debug!(error = %err, "skipping secondary DRM device");
                } else {
                    initialized_nodes.push(node);
                }
            }
        }
    }

    if let Ok(mut renderer) = state.backend.gpus.single_renderer(&primary_gpu_node) {
        state.shm_state.update_formats(renderer.shm_formats());
        if let Err(err) = renderer.bind_wl_display(&display_handle) {
            debug!(error = %err, "EGL wl_display bind skipped");
        }
        let dmabuf_formats = renderer.dmabuf_formats();
        if let Ok(default_feedback) =
            DmabufFeedbackBuilder::new(primary_gpu_node.dev_id(), dmabuf_formats.clone()).build()
        {
            let mut dmabuf_state = DmabufState::new();
            let global = dmabuf_state
                .create_global_with_default_feedback::<KansoState<DrmBackend>>(
                    &display_handle,
                    &default_feedback,
                );
            state.backend.dmabuf_state = Some((dmabuf_state, global));
        } else {
            let mut dmabuf_state = DmabufState::new();
            let global = dmabuf_state
                .create_global::<KansoState<DrmBackend>>(&display_handle, dmabuf_formats);
            state.backend.dmabuf_state = Some((dmabuf_state, global));
        }
    }

    if state.backend.hardware_cfg.explicit_sync {
        if let Some(primary_card) =
            primary_card_node.or_else(|| state.backend.backends.keys().next().copied())
        {
            if let Some(dev) = state.backend.backends.get(&primary_card) {
                let import_fd = dev.drm_output_manager.device().device_fd().clone();
                if supports_syncobj_eventfd(&import_fd) {
                    let syncobj =
                        DrmSyncobjState::new::<KansoState<DrmBackend>>(&display_handle, import_fd);
                    state.backend.syncobj_state = Some(syncobj);
                }
            }
        }
    }

    event_loop
        .handle()
        .insert_source(udev_backend, move |event, _, data| match event {
            UdevEvent::Added { device_id, path } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    if let Err(err) = data.drm_device_added(node, &path) {
                        warn!(error = %err, "failed adding hotplugged DRM device");
                    }
                }
            }
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    data.drm_device_changed(node);
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    data.drm_device_removed(node);
                }
            }
        })
        .map_err(|err| anyhow!("failed inserting udev event source: {err}"))?;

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

    let _ = input_cfg;

    // Autostart runs strictly once per standalone DRM session (never in `--winit` or `--headless`).
    state.run_autostart();

    info!(
        wayland_display = %state.socket_name,
        ipc_socket = %state.ipc.socket_path().display(),
        "DRM/KMS backend ready"
    );

    while state.running {
        if let Err(err) = event_loop.dispatch(None, &mut state) {
            warn!(error = %err, "calloop dispatch error");
            break;
        }
        if state.screencopy_state.has_ready_pending() {
            state.drm_process_pending_screencopy();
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

impl KansoState<DrmBackend> {
    fn drm_device_added(&mut self, node: DrmNode, path: &Path) -> Result<()> {
        if self.backend.backends.contains_key(&node) {
            return Ok(());
        }

        let fd = self
            .backend
            .session
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(|err| anyhow!("session.open failed: {err}"))?;
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(fd));

        let (drm, notifier) = DrmDevice::new(drm_fd.clone(), true)
            .map_err(|err| anyhow!("DrmDevice::new failed: {err}"))?;
        let gbm = GbmDevice::new(drm_fd).map_err(|err| anyhow!("GbmDevice::new failed: {err}"))?;

        let registration_token = self
            .handle
            .insert_source(notifier, move |event, metadata, data| match event {
                DrmEvent::VBlank(crtc) => {
                    data.drm_frame_finish(node, crtc, metadata);
                }
                DrmEvent::Error(err) => {
                    warn!(error = %err, "DRM notifier error");
                }
            })
            .map_err(|err| anyhow!("failed inserting DRM notifier: {err}"))?;

        let render_node = (|| -> Result<DrmNode, egl::Error> {
            let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
            let egl_device = EGLDevice::device_for_display(&egl_display)?;
            if egl_device.is_software() {
                return Ok(self.backend.primary_gpu);
            }
            let r_node = egl_device
                .try_get_render_node()
                .ok()
                .flatten()
                .unwrap_or(node);
            self.backend.gpus.as_mut().add_node(r_node, gbm.clone())?;
            Ok(r_node)
        })()
        .ok();

        let allocator = if render_node.is_some() {
            GbmAllocator::new(
                gbm.clone(),
                GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
            )
        } else if let Some(existing) = self
            .backend
            .backends
            .get(&self.backend.primary_gpu)
            .or_else(|| {
                self.backend
                    .backends
                    .values()
                    .find(|b| b.render_node == Some(self.backend.primary_gpu))
            })
        {
            existing.drm_output_manager.allocator().clone()
        } else {
            return Err(anyhow!(
                "no render GPU allocator available for secondary card"
            ));
        };

        let exporter = GbmFramebufferExporter::new(gbm.clone(), render_node.into());
        let renderer_key = render_node.unwrap_or(self.backend.primary_gpu);
        let render_formats = self
            .backend
            .gpus
            .single_renderer(&renderer_key)
            .map(|mut r| {
                r.as_mut()
                    .egl_context()
                    .dmabuf_render_formats()
                    .iter()
                    .filter(|fmt| render_node.is_some() || fmt.modifier == Modifier::Linear)
                    .copied()
                    .collect::<FormatSet>()
            })
            .unwrap_or_default();

        let cursor_gbm = if self.backend.hardware_cfg.hardware_cursors {
            Some(gbm)
        } else {
            None
        };

        let drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            cursor_gbm,
            SUPPORTED_FORMATS.iter().copied(),
            render_formats,
        );

        self.backend.backends.insert(
            node,
            DeviceBackendData {
                surfaces: HashMap::new(),
                drm_output_manager,
                drm_scanner: DrmScanner::new(),
                render_node,
                registration_token,
            },
        );

        self.drm_device_changed(node);
        Ok(())
    }

    fn drm_device_changed(&mut self, node: DrmNode) {
        let Some(dev) = self.backend.backends.get_mut(&node) else {
            return;
        };
        let scan = match dev
            .drm_scanner
            .scan_connectors(dev.drm_output_manager.device())
        {
            Ok(res) => res,
            Err(err) => {
                warn!(error = %err, "failed scanning DRM connectors");
                return;
            }
        };

        let mut hotplugged = false;
        for event in scan {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    self.drm_connector_connected(node, connector, crtc);
                    hotplugged = true;
                }
                DrmScanEvent::Disconnected {
                    connector,
                    crtc: Some(crtc),
                } => {
                    self.drm_connector_disconnected(node, connector, crtc);
                    hotplugged = true;
                }
                _ => {}
            }
        }

        if hotplugged {
            self.recompute_output_layout();
            self.handle_power_event(PowerEvent::OutputHotplug);
        }
    }

    fn drm_device_removed(&mut self, node: DrmNode) {
        let crtcs: Vec<(connector::Info, crtc::Handle)> = self
            .backend
            .backends
            .get(&node)
            .map(|d| {
                d.drm_scanner
                    .crtcs()
                    .map(|(info, crtc)| (info.clone(), crtc))
                    .collect()
            })
            .unwrap_or_default();

        for (conn, crtc) in crtcs {
            self.drm_connector_disconnected(node, conn, crtc);
        }

        if let Some(mut dev) = self.backend.backends.remove(&node) {
            for (_, mut surface) in dev.surfaces.drain() {
                if let Some(tok) = surface.vblank_throttle_timer.take() {
                    self.handle.remove(tok);
                }
            }
            if let Some(rn) = dev.render_node {
                self.backend.gpus.as_mut().remove_node(&rn);
            }
            self.handle.remove(dev.registration_token);
        }
        self.recompute_output_layout();
    }

    fn drm_connector_connected(
        &mut self,
        node: DrmNode,
        connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        let output_name = format!(
            "{}-{}",
            connector.interface().as_str(),
            connector.interface_id()
        );
        let is_internal = is_internal_connector_name(&output_name);

        let Some(drm_mode) = connector
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| connector.modes().first())
            .copied()
        else {
            warn!(connector = %output_name, "DRM connector has no modes; skipping");
            return;
        };

        let wl_mode = WlMode::from(drm_mode);
        let snapshot = ConnectorSnapshot {
            name: output_name.clone(),
            is_internal,
            preferred_width: wl_mode.size.w.max(1) as u32,
            preferred_height: wl_mode.size.h.max(1) as u32,
            preferred_refresh_mhz: wl_mode.refresh.max(1) as u32,
        };

        // Compute atomic scale and layout BEFORE creating/advertising `wl_output`!
        let mut all_snaps: Vec<ConnectorSnapshot> =
            self.outputs.iter().map(|o| o.snapshot.clone()).collect();
        all_snaps.push(snapshot.clone());
        let scale_rules = convert_scale_rules(&self.config.config.outputs.scale_rules);
        let lid_flag = self.config.config.outputs.lid_closed_external_only && self.lid_closed;
        let decisions = OutputPolicyEngine::compute_layout(
            self.output_mode,
            lid_flag,
            &all_snaps,
            &scale_rules,
        );
        let decision = decisions.last().cloned().unwrap_or(OutputLayoutDecision {
            name: output_name.clone(),
            enabled: true,
            scale: OutputPolicyEngine::resolve_scale(snapshot.preferred_width, &scale_rules),
            logical_x: 0,
            logical_y: 0,
            logical_width: snapshot.preferred_width,
            logical_height: snapshot.preferred_height,
        });

        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = build_output_from_snapshot(
            &snapshot,
            decision.scale,
            (decision.logical_x, decision.logical_y).into(),
            (phys_w as i32, phys_h as i32),
            connector.subpixel().into(),
            Transform::Normal,
        );
        output.user_data().insert_if_missing(|| OutputDrmKey {
            device_id: node,
            crtc,
        });

        let Some(dev) = self.backend.backends.get_mut(&node) else {
            return;
        };
        let render_node = dev.render_node.unwrap_or(self.backend.primary_gpu);
        let drm_device = dev.drm_output_manager.device();
        let Ok(mut planes) = drm_device.planes(&crtc) else {
            warn!(connector = %output_name, "failed querying DRM CRTC planes");
            return;
        };

        if let Ok(driver) = drm_device.get_driver() {
            let dname = driver.name().to_string_lossy().to_ascii_lowercase();
            let ddesc = driver.description().to_string_lossy().to_ascii_lowercase();
            if dname.contains("nvidia") || ddesc.contains("nvidia") {
                planes.overlay.clear();
            }
        }

        let Ok(mut renderer) = self.backend.gpus.single_renderer(&render_node) else {
            warn!(connector = %output_name, "failed acquiring GPU renderer for connector");
            return;
        };

        let drm_output = match dev
            .drm_output_manager
            .lock()
            .initialize_output::<DrmRenderer<'_>, KansoRenderElements<DrmRenderer<'_>>>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                Some(planes),
                &mut renderer,
                &DrmOutputRenderElements::default(),
            ) {
            Ok(out) => out,
            Err(err) => {
                warn!(connector = %output_name, error = %err, "failed initializing DRM output");
                return;
            }
        };

        let global = if decision.enabled {
            let g = output.create_global::<KansoState<DrmBackend>>(&self.display_handle);
            self.space
                .map_output(&output, (decision.logical_x, decision.logical_y));
            Some(g)
        } else {
            None
        };

        dev.surfaces.insert(
            crtc,
            SurfaceData {
                render_node: dev.render_node,
                output: output.clone(),
                drm_output,
                last_presentation_time: None,
                vblank_throttle_timer: None,
                waiting_for_vblank: false,
                render_scheduled: false,
                redraw_pending: false,
                consecutive_errors: 0,
            },
        );

        self.outputs.push(ManagedOutput {
            output,
            global,
            enabled: decision.enabled,
            dpms_on: self.power.is_dpms_on(),
            is_internal,
            snapshot,
            lock_surface: None,
        });

        info!(
            connector = %output_name,
            scale = decision.scale,
            enabled = decision.enabled,
            "initialized DRM connector"
        );

        self.backend.schedule_render(node, crtc);
        self.ipc.broadcast_event(&Event::OutputHotplugged {
            name: output_name.clone(),
            is_internal,
            connected: true,
        });
        if !is_internal {
            self.on_external_output_connected(&output_name);
        }
    }

    fn drm_connector_disconnected(
        &mut self,
        node: DrmNode,
        _connector: connector::Info,
        crtc: crtc::Handle,
    ) {
        if let Some(dev) = self.backend.backends.get_mut(&node) {
            if let Some(mut surface) = dev.surfaces.remove(&crtc) {
                if let Some(tok) = surface.vblank_throttle_timer.take() {
                    self.handle.remove(tok);
                }
                self.space.unmap_output(&surface.output);
            }
        }
        if let Some(pos) = self.outputs.iter().position(|mo| {
            mo.output.user_data().get::<OutputDrmKey>()
                == Some(&OutputDrmKey {
                    device_id: node,
                    crtc,
                })
        }) {
            let mut removed = self.outputs.remove(pos);
            let output_name = removed.output.name();
            let is_internal = removed.is_internal;
            {
                let map = layer_map_for_output(&removed.output);
                for layer in map.layers() {
                    layer.layer_surface().send_close();
                }
            }
            self.screencopy_state.fail_output_frames(&removed.output);
            removed.output.leave_all();
            if let Some(global) = removed.global.take() {
                self.display_handle
                    .remove_global::<KansoState<DrmBackend>>(global);
            }
            self.migrate_output_windows(&output_name);
            self.ipc.broadcast_event(&Event::OutputHotplugged {
                name: output_name,
                is_internal,
                connected: false,
            });
        }
    }

    fn drm_frame_finish(
        &mut self,
        dev_id: DrmNode,
        crtc: crtc::Handle,
        metadata: &mut Option<DrmEventMetadata>,
    ) {
        let primary_gpu = self.backend.primary_gpu;
        let backends = &mut self.backend.backends;
        let loop_handle = &self.backend.loop_handle;
        let Some(dev) = backends.get_mut(&dev_id) else {
            return;
        };
        let Some(surface) = dev.surfaces.get_mut(&crtc) else {
            return;
        };
        if let Some(tok) = surface.vblank_throttle_timer.take() {
            loop_handle.remove(tok);
        }
        surface.waiting_for_vblank = false;

        let output = surface.output.clone();
        let Some(frame_duration) = output
            .current_mode()
            .map(|m| Duration::from_secs_f64(1_000.0 / m.refresh as f64))
        else {
            return;
        };

        let tp = metadata.as_ref().and_then(|meta| match meta.time {
            DrmEventTime::Monotonic(t) if !t.is_zero() => Some(t),
            _ => None,
        });
        let seq = metadata.as_ref().map(|m| m.sequence).unwrap_or(0);
        let (clock, flags) = if let Some(t) = tp {
            (
                t.into(),
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            )
        } else {
            (self.clock.now(), wp_presentation_feedback::Kind::Vsync)
        };

        surface.last_presentation_time = Some(clock);

        let submit_res = surface
            .drm_output
            .frame_submitted()
            .map_err(Into::<SwapBuffersError>::into);
        let reschedule = match submit_res {
            Ok(user_data) => {
                if let Some(mut feedback) = user_data.flatten() {
                    feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags);
                }
                true
            }
            Err(SwapBuffersError::AlreadySwapped) => true,
            Err(SwapBuffersError::TemporaryFailure(err)) => !matches!(
                err.downcast_ref::<DrmError>(),
                Some(DrmError::DeviceInactive)
            ),
            Err(SwapBuffersError::ContextLost(err)) => {
                error!(error = %err, "DRM swapchain context lost");
                false
            }
        };

        if reschedule {
            let next_target = clock + frame_duration;
            let delay = Duration::from_secs_f64(frame_duration.as_secs_f64() * 0.6);
            let same_gpu = surface.render_node.unwrap_or(primary_gpu) == primary_gpu;
            let timer = if same_gpu {
                Timer::from_duration(delay)
            } else {
                Timer::immediate()
            };
            debug!(
                ?dev_id,
                ?crtc,
                redraw_pending = surface.redraw_pending,
                "scheduling post-vblank render check"
            );
            surface.render_scheduled = true;
            match loop_handle.insert_source(timer, move |_, _, state| {
                state.drm_render_surface(dev_id, crtc, next_target);
                TimeoutAction::Drop
            }) {
                Ok(tok) => {
                    surface.vblank_throttle_timer = Some(tok);
                }
                Err(err) => {
                    surface.render_scheduled = false;
                    warn!(?dev_id, ?crtc, error = %err, "failed scheduling post-vblank render");
                }
            }
        }
    }

    fn drm_render_surface(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        frame_target: Time<Monotonic>,
    ) {
        let Some((output, enabled, dpms_on)) = self
            .outputs
            .iter()
            .find(|mo| {
                mo.output.user_data().get::<OutputDrmKey>()
                    == Some(&OutputDrmKey {
                        device_id: node,
                        crtc,
                    })
            })
            .map(|mo| (mo.output.clone(), mo.enabled, mo.dpms_on))
        else {
            return;
        };

        if let Some(dev) = self.backend.backends.get_mut(&node) {
            if let Some(surface) = dev.surfaces.get_mut(&crtc) {
                if let Some(tok) = surface.vblank_throttle_timer.take() {
                    self.backend.loop_handle.remove(tok);
                }
                surface.render_scheduled = false;
                surface.redraw_pending = false;
            }
        }

        if !enabled || !dpms_on {
            self.screencopy_state.fail_output_frames(&output);
            return;
        }

        if let CursorImageStatus::Surface(ref surf) = self.cursor_status {
            if !surf.alive() {
                self.cursor_status = CursorImageStatus::default_named();
            }
        }

        let locked = self.is_session_locked();
        let dnd_icon = if locked { None } else { self.dnd_icon.as_ref() };
        let pointer_loc = self.pointer.current_location();
        let out_geo = self
            .space
            .output_geometry(&output)
            .unwrap_or_else(|| smithay::utils::Rectangle::from_size((1920, 1080).into()));
        let scale = UtilScale::from(output.current_scale().fractional_scale());
        let integer_scale = output.current_scale().integer_scale().max(1);
        let frame_flags = compute_frame_flags(&self.backend.hardware_cfg);
        let primary_gpu = self.backend.primary_gpu;

        let cursor_theme = &self.config.config.general.cursor_theme;
        let cursor_size = self.config.config.general.cursor_size;
        let gpus = &mut self.backend.gpus;
        let backends = &mut self.backend.backends;
        let cursor_cache = &mut self.backend.cursor_cache;
        let loop_handle = &self.backend.loop_handle;

        let Some(dev) = backends.get_mut(&node) else {
            return;
        };
        let Some(surface) = dev.surfaces.get_mut(&crtc) else {
            return;
        };

        let render_node = surface.render_node.unwrap_or(primary_gpu);
        let renderer_res = if primary_gpu == render_node {
            gpus.single_renderer(&render_node)
        } else {
            let fmt = surface.drm_output.format();
            gpus.renderer(&primary_gpu, &render_node, fmt)
        };
        let mut renderer = match renderer_res {
            Ok(r) => r,
            Err(err) => {
                warn!(?node, ?crtc, error = %err, "DRM renderer unavailable");
                self.screencopy_state.fail_output_frames(&output);
                surface.waiting_for_vblank = false;
                schedule_error_recovery(surface, loop_handle, node, crtc);
                return;
            }
        };

        let top = collect_pointer_and_dnd_elements_with_cache(
            out_geo,
            scale,
            integer_scale,
            pointer_loc,
            &self.cursor_status,
            Some(cursor_cache),
            cursor_theme,
            cursor_size,
            dnd_icon,
            &mut renderer,
        );
        let (elements, clear_color) = collect_output_elements(
            locked,
            &self.outputs,
            &self.space,
            &self.wm,
            &self.windows,
            &output,
            &mut renderer,
            top,
        );

        let frame_res =
            surface
                .drm_output
                .render_frame(&mut renderer, &elements, clear_color, frame_flags);

        match frame_res {
            Ok(render_frame_result) => {
                surface.consecutive_errors = 0;
                let rendered = !render_frame_result.is_empty;
                let states = render_frame_result.states;
                if rendered {
                    self.screencopy_state.mark_output_damaged(&output);
                    let feedback = take_output_presentation_feedback(
                        locked,
                        &self.outputs,
                        &output,
                        &self.space,
                        &states,
                    );
                    if let Err(err) = surface.drm_output.queue_frame(Some(feedback)) {
                        warn!(error = %err, "DRM queue_frame error");
                        surface.waiting_for_vblank = false;
                        schedule_error_recovery(surface, loop_handle, node, crtc);
                    } else {
                        surface.waiting_for_vblank = true;
                    }
                } else {
                    surface.waiting_for_vblank = false;
                }

                let now: Duration = frame_target.into();
                post_repaint_output(locked, &self.outputs, &self.space, &output, now, &states);
            }
            Err(RenderFrameError::PrepareFrame(err)) => {
                warn!(error = %err, "DRM prepare frame failed");
                surface.waiting_for_vblank = false;
                schedule_error_recovery(surface, loop_handle, node, crtc);
            }
            Err(RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(err))) => {
                warn!(error = %err, "DRM render frame failed");
                surface.waiting_for_vblank = false;
                schedule_error_recovery(surface, loop_handle, node, crtc);
            }
            Err(RenderFrameError::RenderFrame(OutputDamageTrackerError::OutputNoMode(_))) => {
                warn!("DRM output has no mode");
                surface.waiting_for_vblank = false;
                schedule_error_recovery(surface, loop_handle, node, crtc);
            }
        }

        if self.screencopy_state.has_ready_for_output(&output) {
            let frames = self.screencopy_state.take_ready_for_output(&output);
            if !frames.is_empty() {
                if locked {
                    fail_frames(frames);
                } else {
                    let now: Duration = self.clock.now().into();
                    fulfill_screencopy_frames_with_cache::<DrmRenderer<'_>, GlesTexture>(
                        &mut renderer,
                        Fourcc::Abgr8888,
                        &output,
                        true,
                        locked,
                        &self.outputs,
                        &self.space,
                        &self.wm,
                        &self.windows,
                        pointer_loc,
                        &self.cursor_status,
                        cursor_cache,
                        cursor_theme,
                        cursor_size,
                        dnd_icon,
                        now,
                        frames,
                    );
                }
            }
        }
    }

    fn drm_process_pending_screencopy(&mut self) {
        if !self.screencopy_state.has_ready_pending() {
            return;
        }
        if let CursorImageStatus::Surface(ref surf) = self.cursor_status {
            if !surf.alive() {
                self.cursor_status = CursorImageStatus::default_named();
            }
        }

        let locked = self.is_session_locked();
        let dnd_icon = if locked { None } else { self.dnd_icon.as_ref() };
        let pointer_loc = self.pointer.current_location();
        let now: Duration = self.clock.now().into();
        let primary_gpu = self.backend.primary_gpu;

        for output in self.screencopy_state.ready_outputs() {
            let frames = self.screencopy_state.take_ready_for_output(&output);
            if frames.is_empty() {
                continue;
            }
            let output_active = !locked
                && self
                    .outputs
                    .iter()
                    .any(|mo| mo.output == output && mo.enabled && mo.dpms_on);
            if !output_active {
                fail_frames(frames);
                continue;
            }
            let Some(key) = output.user_data().get::<OutputDrmKey>().copied() else {
                fail_frames(frames);
                continue;
            };
            let Some((render_node, fmt)) = self
                .backend
                .backends
                .get(&key.device_id)
                .and_then(|dev| dev.surfaces.get(&key.crtc))
                .map(|surface| {
                    (
                        surface.render_node.unwrap_or(primary_gpu),
                        surface.drm_output.format(),
                    )
                })
            else {
                fail_frames(frames);
                continue;
            };

            let cursor_theme = &self.config.config.general.cursor_theme;
            let cursor_size = self.config.config.general.cursor_size;
            let gpus = &mut self.backend.gpus;
            let cursor_cache = &mut self.backend.cursor_cache;

            let renderer_res = if primary_gpu == render_node {
                gpus.single_renderer(&render_node)
            } else {
                gpus.renderer(&primary_gpu, &render_node, fmt)
            };
            let Ok(mut renderer) = renderer_res else {
                fail_frames(frames);
                continue;
            };

            fulfill_screencopy_frames_with_cache::<DrmRenderer<'_>, GlesTexture>(
                &mut renderer,
                Fourcc::Abgr8888,
                &output,
                true,
                locked,
                &self.outputs,
                &self.space,
                &self.wm,
                &self.windows,
                pointer_loc,
                &self.cursor_status,
                cursor_cache,
                cursor_theme,
                cursor_size,
                dnd_icon,
                now,
                frames,
            );
        }
    }
}
