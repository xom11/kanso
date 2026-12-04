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
    collect_output_elements, collect_pointer_and_dnd_elements_with_cache,
    has_eligible_frame_callbacks, post_repaint_output, send_pending_frame_callbacks_output,
    take_output_presentation_feedback, CursorCache, KansoRenderElements,
};
use crate::compositor::screencopy::{
    fail_frames, fulfill_screencopy_frames_with_cache, CachedScreencopyTarget,
};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SurfaceRedrawState {
    Idle,
    Queued,
    WaitingForVBlank { redraw_needed: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleAction {
    Noop,
    ScheduleTimer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VBlankAction {
    BecameIdle,
    ScheduleImmediate,
}

impl SurfaceRedrawState {
    fn request_redraw(&mut self) -> ScheduleAction {
        match self {
            Self::Idle => {
                *self = Self::Queued;
                ScheduleAction::ScheduleTimer
            }
            Self::Queued => ScheduleAction::Noop,
            Self::WaitingForVBlank { redraw_needed } => {
                *redraw_needed = true;
                ScheduleAction::Noop
            }
        }
    }

    fn mark_waiting_for_vblank(&mut self) {
        *self = Self::WaitingForVBlank {
            redraw_needed: false,
        };
    }

    fn mark_idle(&mut self) {
        *self = Self::Idle;
    }

    fn on_vblank(&mut self, allow_immediate_if_dirty: bool) -> VBlankAction {
        let dirty = matches!(
            self,
            Self::WaitingForVBlank {
                redraw_needed: true
            } | Self::Queued
        );
        if dirty && allow_immediate_if_dirty {
            *self = Self::Queued;
            VBlankAction::ScheduleImmediate
        } else {
            *self = Self::Idle;
            VBlankAction::BecameIdle
        }
    }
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
    screencopy_target: Option<CachedScreencopyTarget<GlesTexture>>,
    last_presentation_time: Option<Time<Monotonic>>,
    vblank_throttle_timer: Option<RegistrationToken>,
    redraw_state: SurfaceRedrawState,
    consecutive_errors: u32,
}

type DrmDeviceOutputManager = DrmOutputManager<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;

#[allow(clippy::large_enum_variant)]
enum DeviceControl {
    Dormant {
        drm: DrmDevice,
    },
    Active {
        drm_output_manager: DrmDeviceOutputManager,
        render_node: Option<DrmNode>,
    },
}

impl DeviceControl {
    fn drm_device(&self) -> &DrmDevice {
        match self {
            Self::Dormant { drm } => drm,
            Self::Active {
                drm_output_manager, ..
            } => drm_output_manager.device(),
        }
    }

    fn render_node(&self) -> Option<DrmNode> {
        match self {
            Self::Dormant { .. } => None,
            Self::Active { render_node, .. } => *render_node,
        }
    }

    fn output_manager_mut(&mut self) -> Option<&mut DrmDeviceOutputManager> {
        match self {
            Self::Dormant { .. } => None,
            Self::Active {
                drm_output_manager, ..
            } => Some(drm_output_manager),
        }
    }

    fn pause(&mut self) {
        match self {
            Self::Dormant { drm } => drm.pause(),
            Self::Active {
                drm_output_manager, ..
            } => drm_output_manager.pause(),
        }
    }

    fn activate(&mut self) -> std::result::Result<(), DrmError> {
        match self {
            Self::Dormant { drm } => drm.activate(false),
            Self::Active {
                drm_output_manager, ..
            } => drm_output_manager.lock().activate(false),
        }
    }
}

struct DeviceBackendData {
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    control: DeviceControl,
    drm_scanner: DrmScanner,
    registration_token: RegistrationToken,
}

fn is_primary_gpu_node(primary_gpu: DrmNode, node: DrmNode) -> bool {
    if node == primary_gpu {
        return true;
    }
    if node
        .node_with_type(NodeType::Render)
        .and_then(Result::ok)
        .is_some_and(|rn| rn == primary_gpu)
    {
        return true;
    }
    primary_gpu
        .node_with_type(NodeType::Primary)
        .and_then(Result::ok)
        .is_some_and(|pn| pn == node)
}

pub struct DrmBackend {
    pub session: LibSeatSession,
    dh: DisplayHandle,
    loop_handle: LoopHandle<'static, KansoState<DrmBackend>>,
    primary_gpu: DrmNode,
    gpus: GpuManager<GbmGlesBackend<GlesRenderer, DrmDeviceFd>>,
    backends: HashMap<DrmNode, DeviceBackendData>,
    dmabuf_state: DmabufState,
    #[allow(dead_code)]
    dmabuf_global: Option<DmabufGlobal>,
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

        if matches!(surface.redraw_state.request_redraw(), ScheduleAction::Noop) {
            return;
        }

        if let Some(tok) = surface.vblank_throttle_timer.take() {
            self.loop_handle.remove(tok);
        }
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
                surface.redraw_state.mark_idle();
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
        surface.redraw_state.mark_idle();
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
    surface.redraw_state = SurfaceRedrawState::Queued;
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
            surface.redraw_state.mark_idle();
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
                        surface.redraw_state.mark_idle();
                        surface.consecutive_errors = 0;
                        if !enabled {
                            surface.screencopy_target = None;
                            // Clear DRM CRTC state without unmapping Output or removing wl_output.
                            let _ = surface.drm_output.with_compositor(|c| c.clear());
                        } else {
                            surface.drm_output.reset_buffers();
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
                                surface.redraw_state.mark_idle();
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
                            surface.redraw_state.mark_idle();
                            surface.screencopy_target = None;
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

    fn request_redraw_output(&mut self, output: &Output) {
        if let Some(key) = output.user_data().get::<OutputDrmKey>().copied() {
            self.schedule_render(key.device_id, key.crtc);
        }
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
        &mut self.backend.dmabuf_state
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

fn split_colon_drm_path_list(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        // Split only on `:` separating path entries (`:` followed by optional whitespace + `/`),
        // preserving colons inside PCI addresses such as `pci-0000:00:02.0-card`.
        if ch == ':' && raw[idx + 1..].trim_start().starts_with('/') {
            let segment = raw[start..idx].trim();
            if !segment.is_empty() {
                parts.push(segment);
            }
            start = idx + 1;
        }
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn expand_configured_drm_paths(entries: &[String]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for entry in entries {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let direct = PathBuf::from(trimmed);
        if direct.exists() {
            paths.push(direct);
        } else {
            for part in split_colon_drm_path_list(trimmed) {
                paths.push(PathBuf::from(part));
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
        dmabuf_state: DmabufState::new(),
        dmabuf_global: None,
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
                    if data.backend.keyboards.is_empty() {
                        if let Some(kb) = data.seat.get_keyboard() {
                            kb.release_source(data, smithay::input::keyboard::KeyboardSource::MAIN);
                        }
                        data.keybind_tracker.reset();
                    }
                }
                InputEvent::Keyboard { event: kb_ev } => {
                    use smithay::backend::input::{KeyState, KeyboardKeyEvent as _};
                    let count = kb_ev.count();
                    if (kb_ev.state() == KeyState::Pressed && count > 1)
                        || (kb_ev.state() == KeyState::Released && count > 0)
                    {
                        return;
                    }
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
                if let Some(kb) = data.seat.get_keyboard() {
                    kb.release_source(data, smithay::input::keyboard::KeyboardSource::MAIN);
                }
                data.keybind_tracker.reset();
                libinput_context.suspend();
                info!("session paused");
                for dev in data.backend.backends.values_mut() {
                    dev.control.pause();
                }
            }
            SessionEvent::ActivateSession => {
                info!("session activated");
                if let Err(err) = libinput_context.resume() {
                    warn!(error = ?err, "failed resuming libinput context");
                }
                let loop_h = data.handle.clone();
                for dev in data.backend.backends.values_mut() {
                    if let Err(err) = dev.control.activate() {
                        warn!(error = %err, "failed activating DRM device");
                    }
                    for surface in dev.surfaces.values_mut() {
                        if let Some(tok) = surface.vblank_throttle_timer.take() {
                            loop_h.remove(tok);
                        }
                        surface.redraw_state.mark_idle();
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

    let mut effective_primary_gpu = primary_gpu_node;
    if state
        .backend
        .gpus
        .single_renderer(&effective_primary_gpu)
        .is_err()
    {
        let fallback_node = state
            .backend
            .backends
            .values()
            .filter_map(|dev| dev.control.render_node())
            .find(|rn| state.backend.gpus.single_renderer(rn).is_ok());
        if let Some(rn) = fallback_node {
            warn!(
                configured_primary = %primary_gpu_node,
                fallback = %rn,
                "configured primary GPU renderer unavailable; falling back to active render node"
            );
            effective_primary_gpu = rn;
            state.backend.primary_gpu = rn;
        }
    }

    if let Ok(mut renderer) = state.backend.gpus.single_renderer(&effective_primary_gpu) {
        state.shm_state.update_formats(renderer.shm_formats());
        if let Err(err) = renderer.bind_wl_display(&display_handle) {
            debug!(error = %err, "EGL wl_display bind skipped");
        }
        let dmabuf_formats = renderer.dmabuf_formats();
        if let Ok(default_feedback) =
            DmabufFeedbackBuilder::new(effective_primary_gpu.dev_id(), dmabuf_formats.clone())
                .build()
        {
            let global = state
                .backend
                .dmabuf_state
                .create_global_with_default_feedback::<KansoState<DrmBackend>>(
                    &display_handle,
                    &default_feedback,
                );
            state.backend.dmabuf_global = Some(global);
        } else {
            let global = state
                .backend
                .dmabuf_state
                .create_global::<KansoState<DrmBackend>>(&display_handle, dmabuf_formats);
            state.backend.dmabuf_global = Some(global);
        }
    }

    if state.backend.hardware_cfg.explicit_sync {
        let effective_primary_card = effective_primary_gpu
            .node_with_type(NodeType::Primary)
            .and_then(Result::ok);
        if let Some(primary_card) =
            effective_primary_card.or_else(|| state.backend.backends.keys().next().copied())
        {
            if let Some(dev) = state.backend.backends.get(&primary_card) {
                let import_fd = dev.control.drm_device().device_fd().clone();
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

fn build_active_device_control(
    backend: &mut DrmBackend,
    node: DrmNode,
    drm: DrmDevice,
) -> std::result::Result<DeviceControl, Box<(DrmDevice, anyhow::Error)>> {
    let drm_fd = drm.device_fd().clone();
    let gbm = match GbmDevice::new(drm_fd) {
        Ok(g) => g,
        Err(err) => return Err(Box::new((drm, anyhow!("GbmDevice::new failed: {err}")))),
    };

    let render_node = (|| -> Result<Option<DrmNode>, egl::Error> {
        let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
        let egl_device = EGLDevice::device_for_display(&egl_display)?;
        if egl_device.is_software() {
            if is_primary_gpu_node(backend.primary_gpu, node) {
                backend.gpus.as_mut().add_node(node, gbm.clone())?;
                return Ok(Some(node));
            }
            return Ok(None);
        }
        let r_node = egl_device
            .try_get_render_node()
            .ok()
            .flatten()
            .unwrap_or(node);
        backend.gpus.as_mut().add_node(r_node, gbm.clone())?;
        Ok(Some(r_node))
    })()
    .ok()
    .flatten();

    let allocator = if render_node.is_some() {
        GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        )
    } else if let Some(existing_alloc) = backend
        .backends
        .get(&backend.primary_gpu)
        .or_else(|| {
            backend
                .backends
                .values()
                .find(|b| b.control.render_node() == Some(backend.primary_gpu))
        })
        .and_then(|b| match &b.control {
            DeviceControl::Active {
                drm_output_manager, ..
            } => Some(drm_output_manager.allocator().clone()),
            DeviceControl::Dormant { .. } => None,
        })
    {
        existing_alloc
    } else {
        return Err(Box::new((
            drm,
            anyhow!("no render GPU allocator available for secondary card"),
        )));
    };

    let exporter = GbmFramebufferExporter::new(gbm.clone(), render_node.into());
    let renderer_key = render_node.unwrap_or(backend.primary_gpu);
    let render_formats = backend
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

    let cursor_gbm = if backend.hardware_cfg.hardware_cursors {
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

    Ok(DeviceControl::Active {
        drm_output_manager,
        render_node,
    })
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

        let (drm, notifier) =
            DrmDevice::new(drm_fd, true).map_err(|err| anyhow!("DrmDevice::new failed: {err}"))?;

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

        let control = if is_primary_gpu_node(self.backend.primary_gpu, node) {
            match build_active_device_control(&mut self.backend, node, drm) {
                Ok(ctrl) => ctrl,
                Err(boxed) => {
                    let (_drm, err) = *boxed;
                    self.handle.remove(registration_token);
                    return Err(err);
                }
            }
        } else {
            debug!(
                ?node,
                "keeping secondary DRM card dormant until a connector attaches"
            );
            DeviceControl::Dormant { drm }
        };

        self.backend.backends.insert(
            node,
            DeviceBackendData {
                surfaces: HashMap::new(),
                control,
                drm_scanner: DrmScanner::new(),
                registration_token,
            },
        );

        self.drm_device_changed(node);
        Ok(())
    }

    fn ensure_drm_device_active(&mut self, node: DrmNode) -> Result<()> {
        let is_dormant = self
            .backend
            .backends
            .get(&node)
            .is_some_and(|d| matches!(d.control, DeviceControl::Dormant { .. }));
        if !is_dormant {
            return Ok(());
        }

        let Some(mut dev) = self.backend.backends.remove(&node) else {
            return Err(anyhow!("DRM device missing during lazy activation"));
        };

        let result = match dev.control {
            DeviceControl::Dormant { drm } => {
                match build_active_device_control(&mut self.backend, node, drm) {
                    Ok(active) => {
                        info!(
                            ?node,
                            render_node = ?active.render_node(),
                            "lazily activated secondary DRM device"
                        );
                        dev.control = active;
                        Ok(())
                    }
                    Err(boxed) => {
                        let (drm, err) = *boxed;
                        dev.control = DeviceControl::Dormant { drm };
                        Err(err)
                    }
                }
            }
            active @ DeviceControl::Active { .. } => {
                dev.control = active;
                Ok(())
            }
        };

        self.backend.backends.insert(node, dev);
        result
    }

    fn drm_device_changed(&mut self, node: DrmNode) {
        let Some(dev) = self.backend.backends.get_mut(&node) else {
            return;
        };
        let scan = match dev.drm_scanner.scan_connectors(dev.control.drm_device()) {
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
                    if connector.interface() == connector::Interface::Writeback {
                        debug!(
                            interface_id = connector.interface_id(),
                            "ignoring DRM Writeback connector"
                        );
                        continue;
                    }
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
            if let Some(rn) = dev.control.render_node() {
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
        if connector.interface() == connector::Interface::Writeback {
            debug!(
                interface_id = connector.interface_id(),
                "ignoring DRM Writeback connector"
            );
            return;
        }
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

        if let Err(err) = self.ensure_drm_device_active(node) {
            warn!(
                ?node,
                connector = %output_name,
                error = %err,
                "failed activating DRM device for connected output; skipping"
            );
            return;
        }

        let Some(dev) = self.backend.backends.get_mut(&node) else {
            return;
        };
        let device_render_node = dev.control.render_node();
        let render_node = device_render_node.unwrap_or(self.backend.primary_gpu);
        let Some(drm_output_manager) = dev.control.output_manager_mut() else {
            return;
        };
        let drm_device = drm_output_manager.device();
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

        let drm_output = match drm_output_manager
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

        dev.surfaces.insert(
            crtc,
            SurfaceData {
                render_node: device_render_node,
                output: output.clone(),
                drm_output,
                screencopy_target: None,
                last_presentation_time: None,
                vblank_throttle_timer: None,
                redraw_state: SurfaceRedrawState::Idle,
                consecutive_errors: 0,
            },
        );

        self.outputs.push(ManagedOutput {
            output,
            global: None,
            enabled: false,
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

        let output = surface.output.clone();
        let Some(frame_duration) = output
            .current_mode()
            .map(|m| Duration::from_secs_f64(1_000.0 / m.refresh.max(1) as f64))
        else {
            surface.redraw_state.mark_idle();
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
        let allow_reschedule = match submit_res {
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

        match surface.redraw_state.on_vblank(allow_reschedule) {
            VBlankAction::BecameIdle => {}
            VBlankAction::ScheduleImmediate => {
                let next_target = clock + frame_duration;
                debug!(?dev_id, ?crtc, "scheduling immediate post-vblank render");
                match loop_handle.insert_source(Timer::immediate(), move |_, _, state| {
                    state.drm_render_surface(dev_id, crtc, next_target);
                    TimeoutAction::Drop
                }) {
                    Ok(tok) => {
                        surface.vblank_throttle_timer = Some(tok);
                    }
                    Err(err) => {
                        surface.redraw_state.mark_idle();
                        warn!(
                            ?dev_id,
                            ?crtc,
                            error = %err,
                            "failed scheduling immediate post-vblank render"
                        );
                    }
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
                surface.redraw_state.mark_idle();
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
                surface.redraw_state.mark_idle();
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
                let now: Duration = frame_target.into();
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
                        surface.redraw_state.mark_idle();
                        schedule_error_recovery(surface, loop_handle, node, crtc);
                    } else {
                        surface.redraw_state.mark_waiting_for_vblank();
                        post_repaint_output(
                            locked,
                            &self.outputs,
                            &self.space,
                            &output,
                            now,
                            &states,
                        );
                    }
                } else {
                    surface.redraw_state.mark_idle();
                    if has_eligible_frame_callbacks(locked, &self.outputs, &self.space, &output) {
                        let frame_duration = output
                            .current_mode()
                            .map(|m| Duration::from_secs_f64(1_000.0 / m.refresh.max(1) as f64))
                            .unwrap_or_else(|| Duration::from_nanos(16_666_667));
                        let clock_now = self.clock.now();
                        let elapsed = surface
                            .last_presentation_time
                            .map_or(frame_duration, |last| {
                                Duration::from(clock_now).saturating_sub(Duration::from(last))
                            });
                        if elapsed >= frame_duration {
                            send_pending_frame_callbacks_output(
                                locked,
                                &self.outputs,
                                &self.space,
                                &output,
                                now,
                            );
                            surface.last_presentation_time = Some(clock_now);
                        } else if surface.vblank_throttle_timer.is_none() {
                            let remaining = frame_duration - elapsed;
                            let next_target = clock_now + remaining;
                            surface.redraw_state = SurfaceRedrawState::Queued;
                            match loop_handle.insert_source(
                                Timer::from_duration(remaining),
                                move |_, _, state| {
                                    state.drm_render_surface(node, crtc, next_target);
                                    TimeoutAction::Drop
                                },
                            ) {
                                Ok(tok) => {
                                    surface.vblank_throttle_timer = Some(tok);
                                }
                                Err(err) => {
                                    surface.redraw_state.mark_idle();
                                    warn!(
                                        ?node,
                                        ?crtc,
                                        error = %err,
                                        "failed scheduling paced empty-damage callback timer"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Err(RenderFrameError::PrepareFrame(err)) => {
                warn!(error = %err, "DRM prepare frame failed");
                surface.redraw_state.mark_idle();
                schedule_error_recovery(surface, loop_handle, node, crtc);
            }
            Err(RenderFrameError::RenderFrame(OutputDamageTrackerError::Rendering(err))) => {
                warn!(error = %err, "DRM render frame failed");
                surface.redraw_state.mark_idle();
                schedule_error_recovery(surface, loop_handle, node, crtc);
            }
            Err(RenderFrameError::RenderFrame(OutputDamageTrackerError::OutputNoMode(_))) => {
                warn!("DRM output has no mode");
                surface.redraw_state.mark_idle();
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
                        Fourcc::Argb8888,
                        Some(Fourcc::Abgr8888),
                        Some(&mut surface.screencopy_target),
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

            let cursor_theme = &self.config.config.general.cursor_theme;
            let cursor_size = self.config.config.general.cursor_size;
            let gpus = &mut self.backend.gpus;
            let cursor_cache = &mut self.backend.cursor_cache;
            let backends = &mut self.backend.backends;

            let Some(surface) = backends
                .get_mut(&key.device_id)
                .and_then(|dev| dev.surfaces.get_mut(&key.crtc))
            else {
                fail_frames(frames);
                continue;
            };

            let render_node = surface.render_node.unwrap_or(primary_gpu);
            let fmt = surface.drm_output.format();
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
                Fourcc::Argb8888,
                Some(Fourcc::Abgr8888),
                Some(&mut surface.screencopy_target),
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

#[cfg(test)]
mod tests {
    use smithay::backend::drm::compositor::FrameFlags;

    use super::*;

    #[test]
    fn surface_redraw_state_machine_is_event_driven_and_avoids_idle_timers() {
        let mut s = SurfaceRedrawState::Idle;

        // Idle -> Queued requests a timer; duplicate requests coalesce with Noop.
        assert_eq!(s.request_redraw(), ScheduleAction::ScheduleTimer);
        assert_eq!(s, SurfaceRedrawState::Queued);
        assert_eq!(s.request_redraw(), ScheduleAction::Noop);

        // Submitted frame moves to WaitingForVBlank without dirty flag.
        s.mark_waiting_for_vblank();
        assert_eq!(
            s,
            SurfaceRedrawState::WaitingForVBlank {
                redraw_needed: false
            }
        );

        // VBlank while clean goes straight to Idle with zero timer scheduled.
        assert_eq!(s.on_vblank(true), VBlankAction::BecameIdle);
        assert_eq!(s, SurfaceRedrawState::Idle);

        // Dirtied during VBlank waits cleanly and triggers immediate render on VBlank.
        assert_eq!(s.request_redraw(), ScheduleAction::ScheduleTimer);
        s.mark_waiting_for_vblank();
        assert_eq!(s.request_redraw(), ScheduleAction::Noop);
        assert_eq!(
            s,
            SurfaceRedrawState::WaitingForVBlank {
                redraw_needed: true
            }
        );
        assert_eq!(s.on_vblank(true), VBlankAction::ScheduleImmediate);
        assert_eq!(s, SurfaceRedrawState::Queued);

        // Context loss / disallowed reschedule forces Idle even when dirty.
        s.mark_waiting_for_vblank();
        assert_eq!(s.request_redraw(), ScheduleAction::Noop);
        assert_eq!(s.on_vblank(false), VBlankAction::BecameIdle);
        assert_eq!(s, SurfaceRedrawState::Idle);
    }

    #[test]
    fn compute_frame_flags_uses_primary_scanout_any_without_overlay_plane_scanout() {
        let hw = HardwareConfig {
            direct_scanout: true,
            hardware_cursors: true,
            ..HardwareConfig::default()
        };
        let flags = compute_frame_flags(&hw);
        assert!(flags.contains(FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY));
        assert!(flags.contains(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT));
        assert!(!flags.contains(FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT));

        let disabled = HardwareConfig {
            direct_scanout: false,
            hardware_cursors: false,
            ..HardwareConfig::default()
        };
        assert_eq!(compute_frame_flags(&disabled), FrameFlags::empty());
    }

    #[test]
    fn primary_gpu_node_matches_existing_drm_siblings_without_panicking_headless() {
        let Ok(card0) = DrmNode::from_path("/dev/dri/card0") else {
            return;
        };
        assert!(is_primary_gpu_node(card0, card0));
        if let Some(Ok(render)) = card0.node_with_type(NodeType::Render) {
            assert!(is_primary_gpu_node(render, card0));
            assert!(is_primary_gpu_node(card0, render));
            assert!(is_primary_gpu_node(render, render));
            if let Ok(card1) = DrmNode::from_path("/dev/dri/card1") {
                if card1 != card0 {
                    assert!(!is_primary_gpu_node(render, card1));
                }
            }
        }
    }

    #[test]
    fn expand_configured_drm_paths_preserves_pci_colons_and_splits_path_lists() {
        let by_path = "/dev/dri/by-path/pci-0000:00:02.0-card".to_string();
        assert_eq!(
            expand_configured_drm_paths(std::slice::from_ref(&by_path)),
            vec![PathBuf::from(&by_path)]
        );

        let colon_list = "/dev/dri/intel-card:/dev/dri/nvidia-card".to_string();
        assert_eq!(
            expand_configured_drm_paths(&[colon_list]),
            vec![
                PathBuf::from("/dev/dri/intel-card"),
                PathBuf::from("/dev/dri/nvidia-card"),
            ]
        );

        let mixed =
            "/dev/dri/by-path/pci-0000:00:02.0-card : /dev/dri/by-path/pci-0000:01:00.0-card"
                .to_string();
        assert_eq!(
            expand_configured_drm_paths(&[mixed]),
            vec![
                PathBuf::from("/dev/dri/by-path/pci-0000:00:02.0-card"),
                PathBuf::from("/dev/dri/by-path/pci-0000:01:00.0-card"),
            ]
        );
    }
}
