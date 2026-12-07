use std::sync::Mutex;

use smithay::backend::input::{Axis, AxisSource, ButtonState, InputTime};
use smithay::input::pointer::AxisFrame;
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::{ClientId, GlobalId};
use smithay::reexports::wayland_server::protocol::wl_pointer;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};
use smithay::utils::{Logical, Point, Size};
use smithay::wayland::{Dispatch2, GlobalDispatch2};
use tracing::warn;
use wayland_protocols_wlr::virtual_pointer::v1::server::{
    zwlr_virtual_pointer_manager_v1::{self, ZwlrVirtualPointerManagerV1},
    zwlr_virtual_pointer_v1::{self, ZwlrVirtualPointerV1},
};

use super::util::lock_or_recover;

const MANAGER_VERSION: u32 = 2;
const DISCRETE_TO_PIXEL_SCALE: f64 = 15.0;

/// Operations delegated from `zwlr_virtual_pointer_manager_v1` into compositor state.
pub trait VirtualPointerHandler: Sized + 'static {
    fn virtual_pointer_motion(&mut self, delta: Point<f64, Logical>, time: InputTime);
    fn virtual_pointer_motion_absolute(
        &mut self,
        output: Option<&Output>,
        x: u32,
        y: u32,
        x_extent: u32,
        y_extent: u32,
        time: InputTime,
    );
    fn virtual_pointer_button(&mut self, button: u32, state: ButtonState, time: InputTime);
    fn virtual_pointer_axis(&mut self, frame: AxisFrame);
    fn virtual_pointer_frame(&mut self);
}

/// Global user data for `zwlr_virtual_pointer_manager_v1`.
pub struct VirtualPointerGlobalData {
    filter: Box<dyn for<'c> Fn(&'c Client) -> bool + Send + Sync>,
}

impl std::fmt::Debug for VirtualPointerGlobalData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualPointerGlobalData")
            .finish_non_exhaustive()
    }
}

/// User data attached to each `zwlr_virtual_pointer_manager_v1` bound instance.
#[derive(Debug, Default)]
pub struct VirtualPointerManagerUserData;

/// Server state for `zwlr_virtual_pointer_manager_v1` (version 2).
#[derive(Debug)]
pub struct VirtualPointerManagerState {
    global: GlobalId,
}

impl VirtualPointerManagerState {
    #[allow(dead_code)]
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrVirtualPointerManagerV1, VirtualPointerGlobalData>
            + Dispatch<ZwlrVirtualPointerManagerV1, VirtualPointerManagerUserData>
            + Dispatch<ZwlrVirtualPointerV1, VirtualPointerUserData>
            + VirtualPointerHandler,
    {
        Self::new_with_filter::<D, _>(dh, |_| true)
    }

    pub fn new_with_filter<D, F>(dh: &DisplayHandle, filter: F) -> Self
    where
        D: GlobalDispatch<ZwlrVirtualPointerManagerV1, VirtualPointerGlobalData>
            + Dispatch<ZwlrVirtualPointerManagerV1, VirtualPointerManagerUserData>
            + Dispatch<ZwlrVirtualPointerV1, VirtualPointerUserData>
            + VirtualPointerHandler,
        F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZwlrVirtualPointerManagerV1, _>(
            MANAGER_VERSION,
            VirtualPointerGlobalData {
                filter: Box::new(filter),
            },
        );
        Self { global }
    }

    #[allow(dead_code)]
    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

#[derive(Debug, Default)]
struct PendingAxisState {
    source: Option<AxisSource>,
    horizontal: Option<f64>,
    vertical: Option<f64>,
    horizontal_discrete: Option<i32>,
    vertical_discrete: Option<i32>,
    stop_horizontal: bool,
    stop_vertical: bool,
    time: Option<InputTime>,
}

impl PendingAxisState {
    fn has_events(&self) -> bool {
        self.source.is_some()
            || self.horizontal.is_some()
            || self.vertical.is_some()
            || self.horizontal_discrete.is_some()
            || self.vertical_discrete.is_some()
            || self.stop_horizontal
            || self.stop_vertical
    }

    fn push_value(&mut self, axis: Axis, value: f64) {
        let slot = match axis {
            Axis::Horizontal => &mut self.horizontal,
            Axis::Vertical => &mut self.vertical,
        };
        *slot = Some(slot.unwrap_or(0.0) + value);
    }

    fn push_discrete(&mut self, axis: Axis, value: f64, discrete: i32) {
        if value != 0.0 {
            self.push_value(axis, value);
        }
        let disc_slot = match axis {
            Axis::Horizontal => &mut self.horizontal_discrete,
            Axis::Vertical => &mut self.vertical_discrete,
        };
        *disc_slot = Some(disc_slot.unwrap_or(0).saturating_add(discrete));
    }

    fn mark_stop(&mut self, axis: Axis) {
        match axis {
            Axis::Horizontal => self.stop_horizontal = true,
            Axis::Vertical => self.stop_vertical = true,
        }
    }

    fn take_frame(&mut self) -> Option<AxisFrame> {
        if !self.has_events() {
            *self = Self::default();
            return None;
        }
        let state = std::mem::take(self);
        let mut frame = AxisFrame::new(state.time.unwrap_or_else(InputTime::now));
        if let Some(source) = state.source {
            frame = frame.source(source);
        }
        if let Some(val) = state.horizontal.or_else(|| {
            state
                .horizontal_discrete
                .map(|d| f64::from(d) * DISCRETE_TO_PIXEL_SCALE)
        }) {
            frame = frame.value(Axis::Horizontal, val);
        }
        if let Some(val) = state.vertical.or_else(|| {
            state
                .vertical_discrete
                .map(|d| f64::from(d) * DISCRETE_TO_PIXEL_SCALE)
        }) {
            frame = frame.value(Axis::Vertical, val);
        }
        if let Some(discrete) = state.horizontal_discrete {
            frame = frame.v120(Axis::Horizontal, discrete.saturating_mul(120));
        }
        if let Some(discrete) = state.vertical_discrete {
            frame = frame.v120(Axis::Vertical, discrete.saturating_mul(120));
        }
        if state.stop_horizontal {
            frame = frame.stop(Axis::Horizontal);
        }
        if state.stop_vertical {
            frame = frame.stop(Axis::Vertical);
        }
        Some(frame)
    }
}

#[derive(Debug)]
struct VirtualPointerInner {
    output: Option<Output>,
    pending_axis: PendingAxisState,
    pressed_buttons: Vec<u32>,
}

/// User data attached to each `zwlr_virtual_pointer_v1` resource.
#[derive(Debug)]
pub struct VirtualPointerUserData {
    inner: Mutex<VirtualPointerInner>,
}

impl VirtualPointerUserData {
    fn new(output: Option<Output>) -> Self {
        Self {
            inner: Mutex::new(VirtualPointerInner {
                output,
                pending_axis: PendingAxisState::default(),
                pressed_buttons: Vec::new(),
            }),
        }
    }

    fn release_held_buttons<D: VirtualPointerHandler>(&self, state: &mut D) {
        let buttons = {
            let mut inner = lock_or_recover(&self.inner);
            inner.pending_axis = PendingAxisState::default();
            std::mem::take(&mut inner.pressed_buttons)
        };
        if buttons.is_empty() {
            return;
        }
        let now = InputTime::now();
        for button in buttons {
            state.virtual_pointer_button(button, ButtonState::Released, now);
        }
        state.virtual_pointer_frame();
    }
}

/// Map normalized coordinates `[0..=x_extent, 0..=y_extent]` onto a logical rectangle.
pub(crate) fn compute_absolute_position(
    x: u32,
    y: u32,
    x_extent: u32,
    y_extent: u32,
    bounds_origin: Point<f64, Logical>,
    bounds_size: Size<f64, Logical>,
) -> Option<Point<f64, Logical>> {
    if x_extent == 0
        || y_extent == 0
        || !bounds_size.w.is_finite()
        || !bounds_size.h.is_finite()
        || bounds_size.w <= 0.0
        || bounds_size.h <= 0.0
    {
        return None;
    }
    let nx = (f64::from(x) / f64::from(x_extent)).clamp(0.0, 1.0);
    let ny = (f64::from(y) / f64::from(y_extent)).clamp(0.0, 1.0);
    Some(Point::from((
        bounds_origin.x + nx * bounds_size.w,
        bounds_origin.y + ny * bounds_size.h,
    )))
}

fn resolve_input_time(time: u32) -> InputTime {
    if time == 0 {
        InputTime::now()
    } else {
        InputTime::from_millis(time)
    }
}

fn parse_axis(axis: WEnum<wl_pointer::Axis>) -> Option<Axis> {
    match axis {
        WEnum::Value(wl_pointer::Axis::VerticalScroll) => Some(Axis::Vertical),
        WEnum::Value(wl_pointer::Axis::HorizontalScroll) => Some(Axis::Horizontal),
        WEnum::Value(_) | WEnum::Unknown(_) => None,
    }
}

fn parse_axis_source(source: WEnum<wl_pointer::AxisSource>) -> Option<AxisSource> {
    match source {
        WEnum::Value(wl_pointer::AxisSource::Wheel) => Some(AxisSource::Wheel),
        WEnum::Value(wl_pointer::AxisSource::Finger) => Some(AxisSource::Finger),
        WEnum::Value(wl_pointer::AxisSource::Continuous) => Some(AxisSource::Continuous),
        WEnum::Value(wl_pointer::AxisSource::WheelTilt) => Some(AxisSource::WheelTilt),
        WEnum::Value(_) | WEnum::Unknown(_) => None,
    }
}

impl<D> GlobalDispatch2<ZwlrVirtualPointerManagerV1, D> for VirtualPointerGlobalData
where
    D: Dispatch<ZwlrVirtualPointerManagerV1, VirtualPointerManagerUserData>
        + Dispatch<ZwlrVirtualPointerV1, VirtualPointerUserData>
        + VirtualPointerHandler,
{
    fn bind(
        &self,
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrVirtualPointerManagerV1>,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, VirtualPointerManagerUserData);
    }

    fn can_view(&self, client: &Client) -> bool {
        (self.filter)(client)
    }
}

impl<D> Dispatch2<ZwlrVirtualPointerManagerV1, D> for VirtualPointerManagerUserData
where
    D: Dispatch<ZwlrVirtualPointerV1, VirtualPointerUserData> + VirtualPointerHandler,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &Client,
        _resource: &ZwlrVirtualPointerManagerV1,
        request: zwlr_virtual_pointer_manager_v1::Request,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointer { seat: _, id } => {
                data_init.init(id, VirtualPointerUserData::new(None));
            }
            zwlr_virtual_pointer_manager_v1::Request::CreateVirtualPointerWithOutput {
                seat: _,
                output,
                id,
            } => {
                let bound = output.as_ref().and_then(Output::from_resource);
                data_init.init(id, VirtualPointerUserData::new(bound));
            }
            zwlr_virtual_pointer_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D> Dispatch2<ZwlrVirtualPointerV1, D> for VirtualPointerUserData
where
    D: VirtualPointerHandler,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        resource: &ZwlrVirtualPointerV1,
        request: zwlr_virtual_pointer_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_virtual_pointer_v1::Request::Motion { time, dx, dy } => {
                if !dx.is_finite() || !dy.is_finite() {
                    warn!(dx, dy, "ignoring non-finite virtual pointer motion");
                    return;
                }
                state.virtual_pointer_motion((dx, dy).into(), resolve_input_time(time));
            }
            zwlr_virtual_pointer_v1::Request::MotionAbsolute {
                time,
                x,
                y,
                x_extent,
                y_extent,
            } => {
                if x_extent == 0 || y_extent == 0 {
                    warn!(
                        x_extent,
                        y_extent, "ignoring zero-extent virtual pointer motion_absolute"
                    );
                    return;
                }
                let output = lock_or_recover(&self.inner).output.clone();
                state.virtual_pointer_motion_absolute(
                    output.as_ref(),
                    x,
                    y,
                    x_extent,
                    y_extent,
                    resolve_input_time(time),
                );
            }
            zwlr_virtual_pointer_v1::Request::Button {
                time,
                button,
                state: btn_state,
            } => {
                let mapped = match btn_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => ButtonState::Pressed,
                    WEnum::Value(wl_pointer::ButtonState::Released) => ButtonState::Released,
                    WEnum::Value(_) => {
                        warn!("ignoring unknown wl_pointer::ButtonState variant");
                        return;
                    }
                    WEnum::Unknown(raw) => {
                        warn!(raw, "ignoring invalid virtual pointer button state");
                        return;
                    }
                };
                {
                    let mut inner = lock_or_recover(&self.inner);
                    match mapped {
                        ButtonState::Pressed => {
                            if !inner.pressed_buttons.contains(&button) {
                                inner.pressed_buttons.push(button);
                            }
                        }
                        ButtonState::Released => {
                            inner.pressed_buttons.retain(|b| *b != button);
                        }
                    }
                }
                state.virtual_pointer_button(button, mapped, resolve_input_time(time));
            }
            zwlr_virtual_pointer_v1::Request::Axis { time, axis, value } => {
                let Some(parsed_axis) = parse_axis(axis) else {
                    resource.post_error(
                        zwlr_virtual_pointer_v1::Error::InvalidAxis,
                        "invalid virtual pointer axis",
                    );
                    return;
                };
                if !value.is_finite() {
                    warn!(value, "ignoring non-finite virtual pointer axis value");
                    return;
                }
                let mut inner = lock_or_recover(&self.inner);
                inner.pending_axis.push_value(parsed_axis, value);
                inner.pending_axis.time = Some(resolve_input_time(time));
            }
            zwlr_virtual_pointer_v1::Request::AxisSource { axis_source } => {
                let Some(parsed_source) = parse_axis_source(axis_source) else {
                    resource.post_error(
                        zwlr_virtual_pointer_v1::Error::InvalidAxisSource,
                        "invalid virtual pointer axis source",
                    );
                    return;
                };
                lock_or_recover(&self.inner).pending_axis.source = Some(parsed_source);
            }
            zwlr_virtual_pointer_v1::Request::AxisStop { time, axis } => {
                let Some(parsed_axis) = parse_axis(axis) else {
                    resource.post_error(
                        zwlr_virtual_pointer_v1::Error::InvalidAxis,
                        "invalid virtual pointer axis",
                    );
                    return;
                };
                let mut inner = lock_or_recover(&self.inner);
                inner.pending_axis.mark_stop(parsed_axis);
                inner.pending_axis.time = Some(resolve_input_time(time));
            }
            zwlr_virtual_pointer_v1::Request::AxisDiscrete {
                time,
                axis,
                value,
                discrete,
            } => {
                let Some(parsed_axis) = parse_axis(axis) else {
                    resource.post_error(
                        zwlr_virtual_pointer_v1::Error::InvalidAxis,
                        "invalid virtual pointer axis",
                    );
                    return;
                };
                if !value.is_finite() {
                    warn!(
                        value,
                        "ignoring non-finite virtual pointer axis_discrete value"
                    );
                    return;
                }
                let mut inner = lock_or_recover(&self.inner);
                inner
                    .pending_axis
                    .push_discrete(parsed_axis, value, discrete);
                inner.pending_axis.time = Some(resolve_input_time(time));
            }
            zwlr_virtual_pointer_v1::Request::Frame => {
                let frame = lock_or_recover(&self.inner).pending_axis.take_frame();
                if let Some(axis_frame) = frame {
                    state.virtual_pointer_axis(axis_frame);
                }
                state.virtual_pointer_frame();
            }
            zwlr_virtual_pointer_v1::Request::Destroy => {
                self.release_held_buttons(state);
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, _resource: &ZwlrVirtualPointerV1) {
        self.release_held_buttons(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_absolute_position_normal_and_offset() {
        let pos = compute_absolute_position(
            500,
            250,
            1000,
            1000,
            Point::from((-1920.0, 100.0)),
            Size::from((1920.0, 1080.0)),
        )
        .expect("valid extent and bounds");
        assert!((pos.x - (-960.0)).abs() < 1e-6);
        assert!((pos.y - 370.0).abs() < 1e-6);
    }

    #[test]
    fn compute_absolute_position_clamps_overflow_and_rejects_zero() {
        let clamped = compute_absolute_position(
            2000,
            1500,
            1000,
            1000,
            Point::from((0.0, 0.0)),
            Size::from((1280.0, 720.0)),
        )
        .expect("clamped position");
        assert!((clamped.x - 1280.0).abs() < 1e-6);
        assert!((clamped.y - 720.0).abs() < 1e-6);

        assert!(compute_absolute_position(
            10,
            10,
            0,
            1000,
            Point::from((0.0, 0.0)),
            Size::from((1280.0, 720.0)),
        )
        .is_none());
        assert!(compute_absolute_position(
            10,
            10,
            1000,
            0,
            Point::from((0.0, 0.0)),
            Size::from((1280.0, 720.0)),
        )
        .is_none());
        assert!(compute_absolute_position(
            10,
            10,
            1000,
            1000,
            Point::from((0.0, 0.0)),
            Size::from((0.0, 720.0)),
        )
        .is_none());
    }

    #[test]
    fn pending_axis_state_builds_continuous_discrete_and_stop_frames() {
        let mut axis = PendingAxisState::default();
        assert!(axis.take_frame().is_none());

        axis.source = Some(AxisSource::Continuous);
        axis.push_value(Axis::Vertical, 12.5);
        axis.time = Some(InputTime::from_millis(42));
        let frame = axis.take_frame().expect("continuous axis frame");
        assert_eq!(frame.source, Some(AxisSource::Continuous));
        assert_eq!(frame.axis, (0.0, 12.5));
        assert_eq!(frame.v120, None);
        assert_eq!(frame.stop, (false, false));
        assert!(axis.take_frame().is_none());

        axis.source = Some(AxisSource::Wheel);
        axis.push_discrete(Axis::Vertical, 15.0, 1);
        let wheel_frame = axis.take_frame().expect("discrete wheel frame");
        assert_eq!(wheel_frame.source, Some(AxisSource::Wheel));
        assert_eq!(wheel_frame.axis, (0.0, 15.0));
        assert_eq!(wheel_frame.v120, Some((0, 120)));

        axis.source = Some(AxisSource::Wheel);
        axis.push_discrete(Axis::Horizontal, 0.0, 2);
        let fallback_frame = axis.take_frame().expect("discrete fallback frame");
        assert_eq!(fallback_frame.axis, (30.0, 0.0));
        assert_eq!(fallback_frame.v120, Some((240, 0)));

        axis.source = Some(AxisSource::Finger);
        axis.mark_stop(Axis::Horizontal);
        let stop_frame = axis.take_frame().expect("stop frame");
        assert_eq!(stop_frame.source, Some(AxisSource::Finger));
        assert_eq!(stop_frame.stop, (true, false));
    }
}
