use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use kanso_core::{StackingManager, WindowId};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::utils::draw_render_elements;
use smithay::backend::renderer::{
    Bind, ExportMem, Frame, ImportAll, ImportMem, Offscreen, Renderer, Texture, TextureMapping,
};
use smithay::desktop::{Space, Window};
use smithay::input::pointer::CursorImageStatus;
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::{ClientId, GlobalId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{
    Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Scale, Size, Transform,
};
use smithay::wayland::shm::{with_buffer_contents_mut, BufferAccessError, BufferData};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use tracing::{debug, warn};
use wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::{self, ZwlrScreencopyManagerV1},
};

use super::render::{
    collect_output_elements, collect_pointer_and_dnd_elements_with_cache, CursorCache,
    LOCK_CLEAR_COLOR,
};
use super::state::{DndIcon, ManagedOutput, ManagedWindow};
use super::util::lock_or_recover;

const MANAGER_VERSION: u32 = 3;
const SHM_FORMAT: wl_shm::Format = wl_shm::Format::Argb8888;

/// Operations delegated from `zwlr_screencopy_manager_v1` into compositor state.
pub trait ScreencopyHandler: Sized + 'static {
    fn screencopy_state(&mut self) -> &mut ScreencopyManagerState;
    fn screencopy_output_is_active(&self, output: &Output) -> bool;
    fn screencopy_frame_queued(&mut self, output: &Output);
}

/// Global user data for `zwlr_screencopy_manager_v1`.
pub struct ScreencopyGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

impl std::fmt::Debug for ScreencopyGlobalData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreencopyGlobalData")
            .finish_non_exhaustive()
    }
}

/// User data attached to each `zwlr_screencopy_manager_v1` bound instance.
#[derive(Debug, Default)]
pub struct ScreencopyManagerUserData;

#[derive(Debug, Clone)]
enum FrameLifecycle {
    FailedAtInit,
    AwaitingCopy {
        output: Output,
        overlay_cursor: bool,
        geometry: CaptureGeometry,
        format: wl_shm::Format,
    },
    Queued,
    Done,
}

/// User data attached to each `zwlr_screencopy_frame_v1` resource.
#[derive(Debug)]
pub struct ScreencopyFrameUserData {
    state: Mutex<FrameLifecycle>,
}

/// Physical and buffer-coordinate geometry for a screencopy frame capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureGeometry {
    pub output_mode_size: Size<i32, Physical>,
    pub buffer_region: Rectangle<i32, BufferCoords>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

/// A queued screencopy capture waiting to be rendered and copied into `buffer`.
#[derive(Debug, Clone)]
pub struct PendingScreencopy {
    pub frame: ZwlrScreencopyFrameV1,
    pub buffer: WlBuffer,
    pub client_id: ClientId,
    pub output: Output,
    pub overlay_cursor: bool,
    pub copy_with_damage: bool,
    pub geometry: CaptureGeometry,
    pub format: wl_shm::Format,
}

/// Server state for `zwlr_screencopy_manager_v1` (version 3).
#[derive(Debug)]
pub struct ScreencopyManagerState {
    global: GlobalId,
    pending: Vec<PendingScreencopy>,
    damage_epoch: HashMap<String, u64>,
    client_last_epoch: HashMap<(ClientId, String), u64>,
}

impl ScreencopyManagerState {
    #[allow(dead_code)]
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrScreencopyManagerV1, ScreencopyGlobalData>
            + Dispatch<ZwlrScreencopyManagerV1, ScreencopyManagerUserData>
            + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameUserData>
            + ScreencopyHandler,
    {
        Self::new_with_filter::<D, _>(dh, |_| true)
    }

    pub fn new_with_filter<D, F>(dh: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwlrScreencopyManagerV1, ScreencopyGlobalData>
            + Dispatch<ZwlrScreencopyManagerV1, ScreencopyManagerUserData>
            + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameUserData>
            + ScreencopyHandler,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZwlrScreencopyManagerV1, _>(
            MANAGER_VERSION,
            ScreencopyGlobalData {
                filter: Box::new(filter),
            },
        );
        Self {
            global,
            pending: Vec::new(),
            damage_epoch: HashMap::new(),
            client_last_epoch: HashMap::new(),
        }
    }

    #[allow(dead_code)]
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn has_pending_for_output(&self, output: &Output) -> bool {
        self.pending.iter().any(|req| &req.output == output)
    }

    pub fn pending_outputs(&self) -> Vec<Output> {
        let mut outs = Vec::new();
        for req in &self.pending {
            if !outs.contains(&req.output) {
                outs.push(req.output.clone());
            }
        }
        outs
    }

    pub fn take_pending_for_output(&mut self, output: &Output) -> Vec<PendingScreencopy> {
        let mut matched = Vec::new();
        let mut remaining = Vec::new();
        for req in self.pending.drain(..) {
            if &req.output == output {
                matched.push(req);
            } else {
                remaining.push(req);
            }
        }
        self.pending = remaining;
        matched
    }

    /// Record that `output` presented/composited new damage so waiting `copy_with_damage`
    /// requests can be fulfilled.
    pub fn mark_output_damaged(&mut self, output: &Output) {
        let entry = self.damage_epoch.entry(output.name()).or_insert(1);
        *entry = entry.saturating_add(1).max(2);
    }

    fn is_req_ready(&self, req: &PendingScreencopy) -> bool {
        if !req.frame.is_alive() {
            return false;
        }
        if !req.copy_with_damage {
            return true;
        }
        let out_name = req.output.name();
        let current_epoch = self.damage_epoch.get(&out_name).copied().unwrap_or(1);
        let last_seen = self
            .client_last_epoch
            .get(&(req.client_id.clone(), out_name))
            .copied()
            .unwrap_or(0);
        current_epoch > last_seen
    }

    /// Whether any queued screencopy frame is ready to be fulfilled now.
    pub fn has_ready_pending(&self) -> bool {
        self.pending.iter().any(|req| self.is_req_ready(req))
    }

    /// Whether any queued screencopy frame for `output` is ready to be fulfilled now.
    pub fn has_ready_for_output(&self, output: &Output) -> bool {
        self.pending
            .iter()
            .any(|req| &req.output == output && self.is_req_ready(req))
    }

    /// Return outputs that currently have at least one ready screencopy request.
    pub fn ready_outputs(&self) -> Vec<Output> {
        let mut outs = Vec::new();
        for req in &self.pending {
            if self.is_req_ready(req) && !outs.contains(&req.output) {
                outs.push(req.output.clone());
            }
        }
        outs
    }

    /// Drain ready screencopy requests for `output`, leaving undamaged `copy_with_damage`
    /// requests waiting until [`Self::mark_output_damaged`] advances the output epoch.
    pub fn take_ready_for_output(&mut self, output: &Output) -> Vec<PendingScreencopy> {
        let out_name = output.name();
        let current_epoch = self.damage_epoch.get(&out_name).copied().unwrap_or(1);
        let mut matched = Vec::new();
        let mut remaining = Vec::new();

        for req in self.pending.drain(..) {
            if &req.output != output {
                remaining.push(req);
                continue;
            }
            if !req.frame.is_alive() {
                continue;
            }
            if !req.copy_with_damage {
                matched.push(req);
                continue;
            }
            let key = (req.client_id.clone(), out_name.clone());
            let last_seen = self.client_last_epoch.get(&key).copied().unwrap_or(0);
            if current_epoch > last_seen {
                self.client_last_epoch.insert(key, current_epoch);
                matched.push(req);
            } else {
                remaining.push(req);
            }
        }

        self.pending = remaining;
        matched
    }

    pub fn cancel_frame(&mut self, frame_id: &ObjectId) {
        self.pending.retain(|req| &req.frame.id() != frame_id);
    }

    pub fn fail_output_frames(&mut self, output: &Output) {
        let frames = self.take_pending_for_output(output);
        for req in frames {
            fail_frame(&req.frame);
        }
    }
}

/// Compute physical buffer-space capture geometry for an [`Output`] and optional logical sub-region.
pub fn compute_capture_geometry(
    output: &Output,
    logical_region: Option<Rectangle<i32, Logical>>,
) -> Option<CaptureGeometry> {
    let mode = output.current_mode()?;
    let scale = output.current_scale().fractional_scale();
    let transform = output.current_transform();
    compute_capture_geometry_from_parts(mode.size, scale, transform, logical_region)
}

pub(crate) fn compute_capture_geometry_from_parts(
    mode_size: Size<i32, Physical>,
    scale: f64,
    output_transform: Transform,
    logical_region: Option<Rectangle<i32, Logical>>,
) -> Option<CaptureGeometry> {
    if mode_size.w <= 0 || mode_size.h <= 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }

    let render_transform = output_transform.invert();
    let transformed_phys_size = output_transform.transform_size(mode_size);
    if transformed_phys_size.w <= 0 || transformed_phys_size.h <= 0 {
        return None;
    }

    let phys_rect = match logical_region {
        None => Rectangle::from_size(transformed_phys_size),
        Some(req) => {
            if req.size.w <= 0 || req.size.h <= 0 {
                return None;
            }
            let max_w = f64::from(transformed_phys_size.w);
            let max_h = f64::from(transformed_phys_size.h);

            let x0 = (f64::from(req.loc.x) * scale).floor().clamp(0.0, max_w) as i32;
            let y0 = (f64::from(req.loc.y) * scale).floor().clamp(0.0, max_h) as i32;
            let x1 = ((f64::from(req.loc.x) + f64::from(req.size.w)) * scale)
                .ceil()
                .clamp(0.0, max_w) as i32;
            let y1 = ((f64::from(req.loc.y) + f64::from(req.size.h)) * scale)
                .ceil()
                .clamp(0.0, max_h) as i32;

            let w = x1.saturating_sub(x0);
            let h = y1.saturating_sub(y0);
            if w <= 0 || h <= 0 {
                return None;
            }
            Rectangle::new((x0, y0).into(), (w, h).into())
        }
    };

    let buffer_rect_phys = render_transform.transform_rect_in(phys_rect, &transformed_phys_size);
    if buffer_rect_phys.loc.x < 0
        || buffer_rect_phys.loc.y < 0
        || buffer_rect_phys.size.w <= 0
        || buffer_rect_phys.size.h <= 0
    {
        return None;
    }

    let width = u32::try_from(buffer_rect_phys.size.w).ok()?;
    let height = u32::try_from(buffer_rect_phys.size.h).ok()?;
    let stride = width.checked_mul(4)?;
    i32::try_from(stride).ok()?;
    usize::try_from(height)
        .ok()?
        .checked_mul(usize::try_from(stride).ok()?)?;

    let buffer_region = Rectangle::new(
        (buffer_rect_phys.loc.x, buffer_rect_phys.loc.y).into(),
        (buffer_rect_phys.size.w, buffer_rect_phys.size.h).into(),
    );

    Some(CaptureGeometry {
        output_mode_size: mode_size,
        buffer_region,
        width,
        height,
        stride,
    })
}

fn validate_shm_buffer(
    data: BufferData,
    pool_len: usize,
    expected_format: wl_shm::Format,
    geo: CaptureGeometry,
) -> Result<usize, &'static str> {
    if data.format != expected_format {
        return Err("buffer pixel format does not match advertised screencopy format");
    }
    if data.width != geo.width as i32 || data.height != geo.height as i32 {
        return Err("buffer dimensions do not match screencopy frame dimensions");
    }
    if data.stride != geo.stride as i32 {
        return Err("buffer stride does not match screencopy frame stride");
    }
    let offset = usize::try_from(data.offset).map_err(|_| "negative shm buffer offset")?;
    let total_bytes = (geo.height as usize)
        .checked_mul(geo.stride as usize)
        .ok_or("screencopy buffer byte size overflow")?;
    let end = offset
        .checked_add(total_bytes)
        .ok_or("shm buffer end offset overflow")?;
    if end > pool_len {
        return Err("shm pool is smaller than required screencopy buffer range");
    }
    Ok(offset)
}

fn copy_pixels_to_shm_slice(
    src: &[u8],
    src_fourcc: Fourcc,
    dst: &mut [u8],
    dst_format: wl_shm::Format,
    width: usize,
    height: usize,
    dst_stride: usize,
) -> Result<(), &'static str> {
    if width == 0 || height == 0 {
        return Err("empty capture dimensions");
    }
    let row_bytes = width.checked_mul(4).ok_or("row byte size overflow")?;
    if dst_stride < row_bytes {
        return Err("destination stride smaller than row width");
    }
    let required_dst = height
        .checked_mul(dst_stride)
        .ok_or("destination size overflow")?;
    if dst.len() < required_dst {
        return Err("destination slice too small");
    }
    if !src.len().is_multiple_of(height) {
        return Err("source pixel buffer length is not divisible by height");
    }
    let src_stride = src.len() / height;
    if src_stride < row_bytes {
        return Err("source stride smaller than row width");
    }

    let (swizzle_rb, force_opaque) = match (src_fourcc, dst_format) {
        (Fourcc::Argb8888, wl_shm::Format::Argb8888)
        | (Fourcc::Xrgb8888, wl_shm::Format::Xrgb8888) => (false, false),
        (Fourcc::Xrgb8888, wl_shm::Format::Argb8888) => (false, true),
        (Fourcc::Abgr8888, wl_shm::Format::Argb8888)
        | (Fourcc::Xbgr8888, wl_shm::Format::Xrgb8888) => (true, false),
        (Fourcc::Xbgr8888, wl_shm::Format::Argb8888) => (true, true),
        _ => return Err("unsupported pixel format conversion for screencopy"),
    };

    for row in 0..height {
        let s_row = &src[row * src_stride..row * src_stride + row_bytes];
        let d_row = &mut dst[row * dst_stride..row * dst_stride + row_bytes];
        if !swizzle_rb && !force_opaque {
            d_row.copy_from_slice(s_row);
            continue;
        }
        let (s_chunks, _) = s_row.as_chunks::<4>();
        let (d_chunks, _) = d_row.as_chunks_mut::<4>();
        for (s, d) in s_chunks.iter().zip(d_chunks.iter_mut()) {
            if swizzle_rb {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
            } else {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            }
            d[3] = if force_opaque { 0xff } else { s[3] };
        }
    }
    Ok(())
}

fn mark_frame_done(frame: &ZwlrScreencopyFrameV1) {
    if let Some(data) = frame.data::<ScreencopyFrameUserData>() {
        *lock_or_recover(&data.state) = FrameLifecycle::Done;
    }
}

fn fail_frame(frame: &ZwlrScreencopyFrameV1) {
    mark_frame_done(frame);
    if frame.is_alive() {
        frame.failed();
    }
}

/// Fail a batch of taken screencopy requests cleanly.
pub fn fail_frames(frames: Vec<PendingScreencopy>) {
    for req in frames {
        fail_frame(&req.frame);
    }
}

fn handle_capture<D>(
    state: &mut D,
    frame: New<ZwlrScreencopyFrameV1>,
    overlay_cursor: i32,
    wl_output: &smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
    logical_region: Option<Rectangle<i32, Logical>>,
    data_init: &mut DataInit<'_, D>,
) where
    D: Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameUserData> + ScreencopyHandler,
{
    let overlay_cursor = overlay_cursor != 0;
    let resolved = Output::from_resource(wl_output).and_then(|out| {
        if !state.screencopy_output_is_active(&out) {
            return None;
        }
        compute_capture_geometry(&out, logical_region).map(|geo| (out, geo))
    });

    if let Some((out, geometry)) = resolved {
        let frame_res = data_init.init(
            frame,
            ScreencopyFrameUserData {
                state: Mutex::new(FrameLifecycle::AwaitingCopy {
                    output: out,
                    overlay_cursor,
                    geometry,
                    format: SHM_FORMAT,
                }),
            },
        );
        frame_res.buffer(SHM_FORMAT, geometry.width, geometry.height, geometry.stride);
        if frame_res.version() >= 3 {
            frame_res.buffer_done();
        }
    } else {
        let frame_res = data_init.init(
            frame,
            ScreencopyFrameUserData {
                state: Mutex::new(FrameLifecycle::FailedAtInit),
            },
        );
        frame_res.failed();
    }
}

fn handle_copy<D>(
    udata: &ScreencopyFrameUserData,
    state: &mut D,
    client_id: ClientId,
    resource: &ZwlrScreencopyFrameV1,
    buffer: WlBuffer,
    copy_with_damage: bool,
) where
    D: ScreencopyHandler,
{
    let capture_params = {
        let mut guard = lock_or_recover(&udata.state);
        match std::mem::replace(&mut *guard, FrameLifecycle::Done) {
            FrameLifecycle::FailedAtInit => {
                *guard = FrameLifecycle::FailedAtInit;
                return;
            }
            FrameLifecycle::Queued => {
                *guard = FrameLifecycle::Queued;
                drop(guard);
                resource.post_error(
                    zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                    "screencopy frame already used",
                );
                return;
            }
            FrameLifecycle::Done => {
                *guard = FrameLifecycle::Done;
                drop(guard);
                resource.post_error(
                    zwlr_screencopy_frame_v1::Error::AlreadyUsed,
                    "screencopy frame already used",
                );
                return;
            }
            FrameLifecycle::AwaitingCopy {
                output,
                overlay_cursor,
                geometry,
                format,
            } => {
                *guard = FrameLifecycle::Queued;
                (output, overlay_cursor, geometry, format)
            }
        }
    };

    let (output, overlay_cursor, geometry, format) = capture_params;

    match with_buffer_contents_mut(&buffer, |_ptr, pool_len, data| {
        validate_shm_buffer(data, pool_len, format, geometry)
    }) {
        Ok(Ok(_offset)) => {}
        Ok(Err(reason)) => {
            mark_frame_done(resource);
            resource.post_error(zwlr_screencopy_frame_v1::Error::InvalidBuffer, reason);
            return;
        }
        Err(BufferAccessError::NotManaged)
        | Err(BufferAccessError::NotReadable)
        | Err(BufferAccessError::NotWritable) => {
            mark_frame_done(resource);
            resource.post_error(
                zwlr_screencopy_frame_v1::Error::InvalidBuffer,
                "screencopy buffer must be a writable wl_shm buffer",
            );
            return;
        }
        Err(BufferAccessError::BadMap) => {
            fail_frame(resource);
            return;
        }
    }

    if !state.screencopy_output_is_active(&output) {
        fail_frame(resource);
        return;
    }

    state.screencopy_state().pending.push(PendingScreencopy {
        frame: resource.clone(),
        buffer,
        client_id,
        output: output.clone(),
        overlay_cursor,
        copy_with_damage,
        geometry,
        format,
    });
    state.screencopy_frame_queued(&output);
}

/// Cached offscreen render target reused across screencopy captures with matching dimensions.
#[derive(Debug)]
pub struct CachedScreencopyTarget<Target> {
    pub target: Target,
    pub size: Size<i32, BufferCoords>,
    pub fourcc: Fourcc,
}

/// Composite `output` into an offscreen target using [`CursorCache`] for themed HiDPI cursors.
#[allow(clippy::too_many_arguments)]
pub fn fulfill_screencopy_frames_with_cache<R, Target>(
    renderer: &mut R,
    render_fourcc: Fourcc,
    fallback_fourcc: Option<Fourcc>,
    mut target_cache: Option<&mut Option<CachedScreencopyTarget<Target>>>,
    output: &Output,
    output_active: bool,
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    wm: &StackingManager,
    windows: &HashMap<WindowId, ManagedWindow>,
    pointer_location: Point<f64, Logical>,
    cursor_status: &CursorImageStatus,
    cursor_cache: &mut CursorCache,
    cursor_theme: &str,
    cursor_size: u32,
    dnd_icon: Option<&DndIcon>,
    now: Duration,
    frames: Vec<PendingScreencopy>,
) where
    R: Renderer + ImportAll + ImportMem + Offscreen<Target> + Bind<Target> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let alive_frames: Vec<PendingScreencopy> = frames
        .into_iter()
        .filter(|req| req.frame.is_alive())
        .collect();
    if alive_frames.is_empty() {
        return;
    }

    let Some(mode) = output.current_mode() else {
        for req in alive_frames {
            fail_frame(&req.frame);
        }
        return;
    };

    if locked || !output_active || mode.size.w <= 0 || mode.size.h <= 0 {
        for req in alive_frames {
            fail_frame(&req.frame);
        }
        return;
    }

    let (with_cursor, without_cursor): (Vec<_>, Vec<_>) =
        alive_frames.into_iter().partition(|req| req.overlay_cursor);

    for (include_cursor, group) in [(false, without_cursor), (true, with_cursor)] {
        if group.is_empty() {
            continue;
        }
        fulfill_screencopy_group(
            renderer,
            render_fourcc,
            fallback_fourcc,
            target_cache.as_deref_mut(),
            output,
            mode.size,
            include_cursor,
            locked,
            outputs,
            space,
            wm,
            windows,
            pointer_location,
            cursor_status,
            cursor_cache,
            cursor_theme,
            cursor_size,
            dnd_icon,
            now,
            group,
        );
    }
}

fn try_bind_target<R, Target>(renderer: &mut R, target: &mut Target) -> Result<(), R::Error>
where
    R: Bind<Target>,
{
    let fb = renderer.bind(target)?;
    drop(fb);
    Ok(())
}

fn acquire_offscreen_target<R, Target>(
    renderer: &mut R,
    render_fourcc: Fourcc,
    fallback_fourcc: Option<Fourcc>,
    buffer_size: Size<i32, BufferCoords>,
    cached: Option<CachedScreencopyTarget<Target>>,
) -> Result<(Target, Fourcc), R::Error>
where
    R: Renderer + Offscreen<Target> + Bind<Target>,
{
    if let Some(mut entry) = cached.filter(|c| {
        c.size == buffer_size && (c.fourcc == render_fourcc || fallback_fourcc == Some(c.fourcc))
    }) {
        if try_bind_target(renderer, &mut entry.target).is_ok() {
            return Ok((entry.target, entry.fourcc));
        }
    }

    let first_err = match Offscreen::<Target>::create_buffer(renderer, render_fourcc, buffer_size) {
        Ok(mut buf) => match try_bind_target(renderer, &mut buf) {
            Ok(()) => return Ok((buf, render_fourcc)),
            Err(err) => err,
        },
        Err(err) => err,
    };

    if let Some(fb_fourcc) = fallback_fourcc.filter(|&f| f != render_fourcc) {
        debug!(
            primary = ?render_fourcc,
            fallback = ?fb_fourcc,
            error = %first_err,
            "screencopy falling back to secondary offscreen format"
        );
        let mut buf = Offscreen::<Target>::create_buffer(renderer, fb_fourcc, buffer_size)?;
        try_bind_target(renderer, &mut buf)?;
        return Ok((buf, fb_fourcc));
    }

    Err(first_err)
}

#[allow(clippy::too_many_arguments)]
fn fulfill_screencopy_group<R, Target>(
    renderer: &mut R,
    render_fourcc: Fourcc,
    fallback_fourcc: Option<Fourcc>,
    mut target_cache: Option<&mut Option<CachedScreencopyTarget<Target>>>,
    output: &Output,
    mode_size: Size<i32, Physical>,
    include_cursor: bool,
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    wm: &StackingManager,
    windows: &HashMap<WindowId, ManagedWindow>,
    pointer_location: Point<f64, Logical>,
    cursor_status: &CursorImageStatus,
    cursor_cache: &mut CursorCache,
    cursor_theme: &str,
    cursor_size: u32,
    dnd_icon: Option<&DndIcon>,
    now: Duration,
    group: Vec<PendingScreencopy>,
) where
    R: Renderer + ImportAll + ImportMem + Offscreen<Target> + Bind<Target> + ExportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let buffer_size: Size<i32, BufferCoords> = (mode_size.w, mode_size.h).into();
    let output_scale = Scale::from(output.current_scale().fractional_scale());
    let render_transform = output.current_transform().invert();
    let out_geo = space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::from_size((1920, 1080).into()));

    let cached = target_cache.as_deref_mut().and_then(Option::take);
    let (mut target, active_fourcc) = match acquire_offscreen_target(
        renderer,
        render_fourcc,
        fallback_fourcc,
        buffer_size,
        cached,
    ) {
        Ok(res) => res,
        Err(err) => {
            warn!(error = %err, "screencopy failed preparing offscreen render target");
            for req in group {
                fail_frame(&req.frame);
            }
            return;
        }
    };

    let top = if include_cursor && !locked {
        let integer_scale = output.current_scale().integer_scale().max(1);
        collect_pointer_and_dnd_elements_with_cache(
            out_geo,
            output_scale,
            integer_scale,
            pointer_location,
            cursor_status,
            Some(cursor_cache),
            cursor_theme,
            cursor_size,
            dnd_icon,
            renderer,
        )
    } else {
        Vec::new()
    };

    let (elements, clear_color) =
        if locked && outputs.iter().any(|o| &o.output == output && !o.dpms_on) {
            (Vec::new(), LOCK_CLEAR_COLOR)
        } else {
            collect_output_elements(locked, outputs, space, wm, windows, output, renderer, top)
        };

    let mut fb = match renderer.bind(&mut target) {
        Ok(fb) => fb,
        Err(err) => {
            warn!(error = %err, "screencopy failed binding offscreen render target");
            for req in group {
                fail_frame(&req.frame);
            }
            return;
        }
    };

    let full_damage = [Rectangle::from_size(
        render_transform.transform_size(mode_size),
    )];

    let render_res: Result<(), R::Error> = (|| {
        let mut frame = renderer.render(&mut fb, mode_size, render_transform)?;
        frame.clear(clear_color, &full_damage)?;
        let _ = draw_render_elements(&mut frame, output_scale, &elements, &full_damage)?;
        let sync = frame.finish()?;
        renderer.wait(&sync)?;
        Ok(())
    })();

    if let Err(err) = render_res {
        warn!(error = %err, "screencopy offscreen render failed");
        drop(fb);
        for req in group {
            fail_frame(&req.frame);
        }
        return;
    }

    let mut cache_healthy = true;
    for req in group {
        if !req.frame.is_alive() {
            continue;
        }
        if !req.buffer.is_alive() {
            fail_frame(&req.frame);
            continue;
        }

        let reg = req.geometry.buffer_region;
        let reg_end_x = reg.loc.x.saturating_add(reg.size.w);
        let reg_end_y = reg.loc.y.saturating_add(reg.size.h);
        if req.geometry.output_mode_size != mode_size
            || reg.loc.x < 0
            || reg.loc.y < 0
            || reg.size.w <= 0
            || reg.size.h <= 0
            || reg_end_x > mode_size.w
            || reg_end_y > mode_size.h
        {
            debug!("screencopy capture geometry no longer fits active output mode");
            fail_frame(&req.frame);
            continue;
        }

        let mapping = match renderer.copy_framebuffer(&fb, reg, active_fourcc) {
            Ok(m) => m,
            Err(err) => {
                warn!(error = %err, "screencopy copy_framebuffer failed");
                cache_healthy = false;
                fail_frame(&req.frame);
                continue;
            }
        };
        let src_fourcc = TextureMapping::format(&mapping);
        let src_bytes = match renderer.map_texture(&mapping) {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "screencopy map_texture failed");
                cache_healthy = false;
                fail_frame(&req.frame);
                continue;
            }
        };

        let copy_res = with_buffer_contents_mut(&req.buffer, |ptr, pool_len, data| {
            let offset = validate_shm_buffer(data, pool_len, req.format, req.geometry)?;
            let total_bytes = (req.geometry.height as usize)
                .checked_mul(req.geometry.stride as usize)
                .ok_or("screencopy buffer size overflow")?;
            // Safety: Smithay guarantees `ptr` points to a mapped shm pool of at least `pool_len` bytes
            // for the duration of this closure.
            let dst_pool = unsafe { std::slice::from_raw_parts_mut(ptr, pool_len) };
            copy_pixels_to_shm_slice(
                src_bytes,
                src_fourcc,
                &mut dst_pool[offset..offset + total_bytes],
                req.format,
                req.geometry.width as usize,
                req.geometry.height as usize,
                req.geometry.stride as usize,
            )
        });

        match copy_res {
            Ok(Ok(())) => {
                mark_frame_done(&req.frame);
                req.frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
                if req.copy_with_damage && req.frame.version() >= 2 {
                    req.frame
                        .damage(0, 0, req.geometry.width, req.geometry.height);
                }
                let secs = now.as_secs();
                req.frame.ready(
                    (secs >> 32) as u32,
                    (secs & 0xffff_ffff) as u32,
                    now.subsec_nanos(),
                );
            }
            Ok(Err(reason)) => {
                warn!(%reason, "screencopy pixel copy rejected");
                fail_frame(&req.frame);
            }
            Err(err) => {
                warn!(error = ?err, "screencopy shm buffer access failed");
                fail_frame(&req.frame);
            }
        }
    }

    drop(fb);
    if cache_healthy {
        if let Some(slot) = target_cache {
            *slot = Some(CachedScreencopyTarget {
                target,
                size: buffer_size,
                fourcc: active_fourcc,
            });
        }
    }
}

impl<D> GlobalDispatch2<ZwlrScreencopyManagerV1, D> for ScreencopyGlobalData
where
    D: Dispatch<ZwlrScreencopyManagerV1, ScreencopyManagerUserData>
        + Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameUserData>
        + ScreencopyHandler,
{
    fn bind(
        &self,
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrScreencopyManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ScreencopyManagerUserData);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwlrScreencopyManagerV1, D> for ScreencopyManagerUserData
where
    D: Dispatch<ZwlrScreencopyFrameV1, ScreencopyFrameUserData> + ScreencopyHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        _resource: &ZwlrScreencopyManagerV1,
        request: zwlr_screencopy_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_screencopy_manager_v1::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                handle_capture(state, frame, overlay_cursor, &output, None, data_init);
            }
            zwlr_screencopy_manager_v1::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => {
                let region = Rectangle::new((x, y).into(), (width, height).into());
                handle_capture(
                    state,
                    frame,
                    overlay_cursor,
                    &output,
                    Some(region),
                    data_init,
                );
            }
            zwlr_screencopy_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D> Dispatch2<ZwlrScreencopyFrameV1, D> for ScreencopyFrameUserData
where
    D: ScreencopyHandler,
{
    fn request(
        &self,
        state: &mut D,
        client: &Client,
        resource: &ZwlrScreencopyFrameV1,
        request: zwlr_screencopy_frame_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_screencopy_frame_v1::Request::Copy { buffer } => {
                handle_copy(self, state, client.id(), resource, buffer, false);
            }
            zwlr_screencopy_frame_v1::Request::CopyWithDamage { buffer } => {
                handle_copy(self, state, client.id(), resource, buffer, true);
            }
            zwlr_screencopy_frame_v1::Request::Destroy => {
                *lock_or_recover(&self.state) = FrameLifecycle::Done;
                state.screencopy_state().cancel_frame(&resource.id());
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, resource: &ZwlrScreencopyFrameV1) {
        *lock_or_recover(&self.state) = FrameLifecycle::Done;
        state.screencopy_state().cancel_frame(&resource.id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_full_output_normal_transform() {
        let geo =
            compute_capture_geometry_from_parts((1920, 1080).into(), 1.25, Transform::Normal, None)
                .expect("valid output geometry");
        assert_eq!(geo.width, 1920);
        assert_eq!(geo.height, 1080);
        assert_eq!(geo.stride, 1920 * 4);
        assert_eq!(geo.buffer_region, Rectangle::from_size((1920, 1080).into()));
    }

    #[test]
    fn geometry_fractional_region_and_clamping() {
        let geo = compute_capture_geometry_from_parts(
            (1920, 1080).into(),
            1.25,
            Transform::Normal,
            Some(Rectangle::new((100, 50).into(), (200, 100).into())),
        )
        .expect("valid region geometry");
        assert_eq!(geo.width, 250);
        assert_eq!(geo.height, 126);
        assert_eq!(geo.stride, 250 * 4);
        assert_eq!(
            geo.buffer_region,
            Rectangle::new((125, 62).into(), (250, 126).into())
        );

        let clamped = compute_capture_geometry_from_parts(
            (1920, 1080).into(),
            1.0,
            Transform::Normal,
            Some(Rectangle::new((-10, 1000).into(), (100, 200).into())),
        )
        .expect("partially overlapping region clamps cleanly");
        assert_eq!(clamped.width, 90);
        assert_eq!(clamped.height, 80);
        assert_eq!(
            clamped.buffer_region,
            Rectangle::new((0, 1000).into(), (90, 80).into())
        );
    }

    #[test]
    fn geometry_rejects_empty_out_of_bounds_and_overflow() {
        assert!(compute_capture_geometry_from_parts(
            (1920, 1080).into(),
            1.0,
            Transform::Normal,
            Some(Rectangle::new((50000, 50000).into(), (100, 100).into())),
        )
        .is_none());

        assert!(compute_capture_geometry_from_parts(
            (1920, 1080).into(),
            1.0,
            Transform::Normal,
            Some(Rectangle::new((10, 10).into(), (0, 50).into())),
        )
        .is_none());

        assert!(compute_capture_geometry_from_parts(
            (1920, 1080).into(),
            1.0,
            Transform::Normal,
            Some(Rectangle::new((i32::MAX, 0).into(), (100, 100).into())),
        )
        .is_none());
    }

    #[test]
    fn geometry_flipped180_maps_top_region_to_bottom_buffer_rows() {
        let geo = compute_capture_geometry_from_parts(
            (1280, 720).into(),
            1.0,
            Transform::Flipped180,
            Some(Rectangle::new((10, 20).into(), (100, 50).into())),
        )
        .expect("flipped180 geometry");
        assert_eq!(
            geo.buffer_region,
            Rectangle::new((10, 650).into(), (100, 50).into())
        );
    }

    #[test]
    fn validate_shm_buffer_checks_fields_and_pool_bounds() {
        let geo =
            compute_capture_geometry_from_parts((100, 50).into(), 1.0, Transform::Normal, None)
                .expect("geo");

        let ok = BufferData {
            offset: 64,
            width: 100,
            height: 50,
            stride: 400,
            format: wl_shm::Format::Argb8888,
        };
        assert_eq!(
            validate_shm_buffer(ok, 64 + 20_000, wl_shm::Format::Argb8888, geo),
            Ok(64)
        );

        let wrong_fmt = BufferData {
            format: wl_shm::Format::Xbgr8888,
            ..ok
        };
        assert!(
            validate_shm_buffer(wrong_fmt, 64 + 20_000, wl_shm::Format::Argb8888, geo).is_err()
        );

        let wrong_dims = BufferData { width: 99, ..ok };
        assert!(
            validate_shm_buffer(wrong_dims, 64 + 20_000, wl_shm::Format::Argb8888, geo).is_err()
        );

        let wrong_stride = BufferData { stride: 404, ..ok };
        assert!(
            validate_shm_buffer(wrong_stride, 64 + 20_200, wl_shm::Format::Argb8888, geo).is_err()
        );

        let neg_offset = BufferData { offset: -4, ..ok };
        assert!(
            validate_shm_buffer(neg_offset, 64 + 20_000, wl_shm::Format::Argb8888, geo).is_err()
        );

        assert!(validate_shm_buffer(ok, 64 + 19_999, wl_shm::Format::Argb8888, geo).is_err());
    }

    #[test]
    fn copy_pixels_direct_and_abgr_to_argb_swizzle() {
        let src_argb = vec![31, 23, 20, 255, 10, 20, 30, 255];
        let mut dst = vec![0u8; 8];
        copy_pixels_to_shm_slice(
            &src_argb,
            Fourcc::Argb8888,
            &mut dst,
            wl_shm::Format::Argb8888,
            2,
            1,
            8,
        )
        .expect("direct argb copy");
        assert_eq!(dst, src_argb);

        // ABGR8888 in memory on little-endian is [R, G, B, A]; ARGB8888 is [B, G, R, A].
        let src_abgr = vec![20, 23, 31, 255, 30, 20, 10, 255];
        let mut dst_swizzled = vec![0u8; 8];
        copy_pixels_to_shm_slice(
            &src_abgr,
            Fourcc::Abgr8888,
            &mut dst_swizzled,
            wl_shm::Format::Argb8888,
            2,
            1,
            8,
        )
        .expect("abgr->argb swizzle");
        assert_eq!(dst_swizzled, src_argb);
    }
}
