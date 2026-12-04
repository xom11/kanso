use std::borrow::Cow;

use kanso_core::LogicalRect;
use smithay::backend::input::InputTime;
use smithay::desktop::{layer_map_for_output, LayerSurface, PopupKind, WindowSurfaceType};
use smithay::input::dnd::{DndFocus, OfferData, Source};
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
    GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
    GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
};
use smithay::input::tablet::tool::{
    AxisFrame as TabletAxisFrame, ButtonEvent as TabletButtonEvent, DownEvent as TabletDownEvent,
    MotionEvent as TabletMotionEvent, TabletToolTarget, UpEvent as TabletUpEvent,
};
use smithay::input::tablet::Tablet;
use smithay::input::touch::{
    DownEvent as TouchDownEvent, FrameMarker, MotionEvent as TouchMotionEvent, OrientationEvent,
    ShapeEvent, TouchTarget, UpEvent as TouchUpEvent,
};
use smithay::input::Seat;
use smithay::output::Output;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::{IsAlive, Logical, Point, Serial};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::WlOfferData;
use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer};

use super::backend::BackendOps;
use super::state::KansoState;

/// Unified seat focus target wrapping a `WlSurface` while supporting `From<PopupKind>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget(pub WlSurface);

impl IsAlive for FocusTarget {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for FocusTarget {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        Some(Cow::Borrowed(&self.0))
    }

    #[inline]
    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        self.0.same_client_as(object_id)
    }
}

impl From<WlSurface> for FocusTarget {
    #[inline]
    fn from(surface: WlSurface) -> Self {
        Self(surface)
    }
}

impl From<&WlSurface> for FocusTarget {
    #[inline]
    fn from(surface: &WlSurface) -> Self {
        Self(surface.clone())
    }
}

impl From<PopupKind> for FocusTarget {
    #[inline]
    fn from(popup: PopupKind) -> Self {
        Self(popup.wl_surface().clone())
    }
}

impl From<FocusTarget> for WlSurface {
    #[inline]
    fn from(target: FocusTarget) -> Self {
        target.0
    }
}

impl<B: BackendOps + 'static> KeyboardTarget<KansoState<B>> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        KeyboardTarget::enter(&self.0, seat, data, keys, serial);
    }

    fn leave(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, serial: Serial) {
        KeyboardTarget::leave(&self.0, seat, data, serial);
    }

    fn key(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        KeyboardTarget::key(&self.0, seat, data, key, state, serial, time);
    }

    fn modifiers(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        KeyboardTarget::modifiers(&self.0, seat, data, modifiers, serial);
    }
}

impl<B: BackendOps + 'static> PointerTarget<KansoState<B>> for FocusTarget {
    fn enter(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &MotionEvent) {
        PointerTarget::enter(&self.0, seat, data, event);
    }

    fn motion(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &MotionEvent) {
        PointerTarget::motion(&self.0, seat, data, event);
    }

    fn relative_motion(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &RelativeMotionEvent,
    ) {
        PointerTarget::relative_motion(&self.0, seat, data, event);
    }

    fn button(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &ButtonEvent) {
        PointerTarget::button(&self.0, seat, data, event);
    }

    fn axis(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, frame: AxisFrame) {
        PointerTarget::axis(&self.0, seat, data, frame);
    }

    fn frame(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>) {
        PointerTarget::frame(&self.0, seat, data);
    }

    fn leave(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        serial: Serial,
        time: InputTime,
    ) {
        PointerTarget::leave(&self.0, seat, data, serial, time);
    }

    fn gesture_swipe_begin(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GestureSwipeBeginEvent,
    ) {
        self.0.gesture_swipe_begin(seat, data, event);
    }

    fn gesture_swipe_update(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GestureSwipeUpdateEvent,
    ) {
        self.0.gesture_swipe_update(seat, data, event);
    }

    fn gesture_swipe_end(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GestureSwipeEndEvent,
    ) {
        self.0.gesture_swipe_end(seat, data, event);
    }

    fn gesture_pinch_begin(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GesturePinchBeginEvent,
    ) {
        self.0.gesture_pinch_begin(seat, data, event);
    }

    fn gesture_pinch_update(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GesturePinchUpdateEvent,
    ) {
        self.0.gesture_pinch_update(seat, data, event);
    }

    fn gesture_pinch_end(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GesturePinchEndEvent,
    ) {
        self.0.gesture_pinch_end(seat, data, event);
    }

    fn gesture_hold_begin(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GestureHoldBeginEvent,
    ) {
        self.0.gesture_hold_begin(seat, data, event);
    }

    fn gesture_hold_end(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &GestureHoldEndEvent,
    ) {
        self.0.gesture_hold_end(seat, data, event);
    }
}

impl<B: BackendOps + 'static> TouchTarget<KansoState<B>> for FocusTarget {
    fn down(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &TouchDownEvent) {
        TouchTarget::down(&self.0, seat, data, event);
    }

    fn up(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &TouchUpEvent) {
        TouchTarget::up(&self.0, seat, data, event);
    }

    fn motion(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &TouchMotionEvent,
    ) {
        TouchTarget::motion(&self.0, seat, data, event);
    }

    fn frame(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, marker: FrameMarker) {
        TouchTarget::frame(&self.0, seat, data, marker);
    }

    fn cancel(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, marker: FrameMarker) {
        TouchTarget::cancel(&self.0, seat, data, marker);
    }

    fn shape(&self, seat: &Seat<KansoState<B>>, data: &mut KansoState<B>, event: &ShapeEvent) {
        self.0.shape(seat, data, event);
    }

    fn orientation(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        event: &OrientationEvent,
    ) {
        self.0.orientation(seat, data, event);
    }

    fn last_frame(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
    ) -> Option<FrameMarker> {
        self.0.last_frame(seat, data)
    }
}

impl<B: BackendOps + 'static> TabletToolTarget<KansoState<B>> for FocusTarget {
    fn proximity_in(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        tablet: &Tablet,
        serial: Serial,
    ) {
        self.0
            .proximity_in(seat, data, tool_descriptor, tablet, serial);
    }

    fn proximity_out(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
    ) {
        self.0.proximity_out(seat, data, tool_descriptor);
    }

    fn down(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &TabletDownEvent,
    ) {
        TabletToolTarget::down(&self.0, seat, data, tool_descriptor, event);
    }

    fn up(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &TabletUpEvent,
    ) {
        TabletToolTarget::up(&self.0, seat, data, tool_descriptor, event);
    }

    fn motion(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &TabletMotionEvent,
    ) {
        TabletToolTarget::motion(&self.0, seat, data, tool_descriptor, event);
    }

    fn axis(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        frame: TabletAxisFrame,
    ) {
        TabletToolTarget::axis(&self.0, seat, data, tool_descriptor, frame);
    }

    fn button(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &TabletButtonEvent,
    ) {
        TabletToolTarget::button(&self.0, seat, data, tool_descriptor, event);
    }

    fn frame(
        &self,
        seat: &Seat<KansoState<B>>,
        data: &mut KansoState<B>,
        tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        time: InputTime,
    ) {
        TabletToolTarget::frame(&self.0, seat, data, tool_descriptor, time);
    }
}

pub struct KansoOfferData<S: Source>(WlOfferData<S>);

impl<S: Source> OfferData for KansoOfferData<S> {
    fn disable(&self) {
        self.0.disable();
    }

    fn drop(&self) {
        self.0.drop();
    }

    fn validated(&self) -> bool {
        self.0.validated()
    }
}

impl<B: BackendOps + 'static> DndFocus<KansoState<B>> for FocusTarget {
    type OfferData<S>
        = KansoOfferData<S>
    where
        S: Source;

    fn enter<S: Source>(
        &self,
        data: &mut KansoState<B>,
        dh: &DisplayHandle,
        source: std::sync::Arc<S>,
        seat: &Seat<KansoState<B>>,
        location: Point<f64, Logical>,
        serial: &Serial,
    ) -> Option<KansoOfferData<S>> {
        DndFocus::enter(&self.0, data, dh, source, seat, location, serial).map(KansoOfferData)
    }

    fn motion<S: Source>(
        &self,
        data: &mut KansoState<B>,
        offer: Option<&mut KansoOfferData<S>>,
        seat: &Seat<KansoState<B>>,
        location: Point<f64, Logical>,
        time: InputTime,
    ) {
        DndFocus::motion(&self.0, data, offer.map(|o| &mut o.0), seat, location, time);
    }

    fn leave<S: Source>(
        &self,
        data: &mut KansoState<B>,
        offer: Option<&mut KansoOfferData<S>>,
        seat: &Seat<KansoState<B>>,
    ) {
        DndFocus::leave(&self.0, data, offer.map(|o| &mut o.0), seat);
    }

    fn drop<S: Source>(
        &self,
        data: &mut KansoState<B>,
        offer: Option<&mut KansoOfferData<S>>,
        seat: &Seat<KansoState<B>>,
    ) {
        DndFocus::drop(&self.0, data, offer.map(|o| &mut o.0), seat);
    }
}

/// Hit-test result from [`KansoState::surface_under`].
pub struct SurfaceHit {
    pub target: FocusTarget,
    pub surface_loc: Point<f64, Logical>,
    pub window_id: Option<kanso_core::WindowId>,
    pub layer_surface: Option<LayerSurface>,
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Compute the global output rectangle for `output`.
    pub fn output_logical_rect(&self, output: &Output) -> LogicalRect {
        if let Some(geo) = self.space.output_geometry(output) {
            return LogicalRect::new(
                geo.loc.x as f64,
                geo.loc.y as f64,
                geo.size.w.max(1) as f64,
                geo.size.h.max(1) as f64,
            );
        }
        let loc = output.current_location();
        let size = output
            .current_mode()
            .map(|m| {
                m.size
                    .to_f64()
                    .to_logical(output.current_scale().fractional_scale())
            })
            .unwrap_or_else(|| (1920.0, 1080.0).into());
        LogicalRect::new(loc.x as f64, loc.y as f64, size.w.max(1.0), size.h.max(1.0))
    }

    /// Compute the usable workarea on `output` in global logical coordinates after
    /// subtracting layer-shell exclusive zones.
    pub fn workarea_for_output(&self, output: &Output) -> LogicalRect {
        let out_rect = self.output_logical_rect(output);
        let map = layer_map_for_output(output);
        let zone = map.non_exclusive_zone();
        if zone.size.w <= 0 || zone.size.h <= 0 {
            return out_rect;
        }
        LogicalRect::new(
            out_rect.x + zone.loc.x as f64,
            out_rect.y + zone.loc.y as f64,
            zone.size.w as f64,
            zone.size.h as f64,
        )
    }

    /// Find the enabled output under `pos`, falling back to the first enabled output.
    pub fn output_at(&self, pos: Point<f64, Logical>) -> Option<Output> {
        let pt = pos.to_i32_round();
        self.outputs
            .iter()
            .filter(|o| o.enabled)
            .find(|o| {
                self.space
                    .output_geometry(&o.output)
                    .is_some_and(|geo| geo.contains(pt))
            })
            .map(|o| o.output.clone())
            .or_else(|| self.primary_enabled_output())
    }

    /// Return the primary enabled output, if any.
    pub fn primary_enabled_output(&self) -> Option<Output> {
        self.outputs
            .iter()
            .find(|o| o.enabled)
            .map(|o| o.output.clone())
            .or_else(|| self.outputs.first().map(|o| o.output.clone()))
    }

    /// Look up an enabled [`Output`] by name.
    pub fn output_by_name(&self, name: &str) -> Option<Output> {
        self.outputs
            .iter()
            .find(|o| o.enabled && o.output.name() == name)
            .map(|o| o.output.clone())
    }

    /// Strict top-to-bottom hit-testing honoring session lock, layer-shell input regions,
    /// and [`StackingManager::render_order_for_output()`].
    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<SurfaceHit> {
        let output = self.output_at(pos)?;
        let out_geo = self.space.output_geometry(&output)?;
        let local_pos = pos - out_geo.loc.to_f64();

        if self.is_session_locked() {
            let managed = self.outputs.iter().find(|o| o.output == output)?;
            let lock_surface = managed.lock_surface.as_ref()?;
            let wl_surface = lock_surface.wl_surface();
            if let Some((surf, surf_loc)) = smithay::desktop::utils::under_from_surface_tree(
                wl_surface,
                local_pos,
                (0, 0),
                WindowSurfaceType::ALL,
            ) {
                return Some(SurfaceHit {
                    target: FocusTarget(surf),
                    surface_loc: (surf_loc + out_geo.loc).to_f64(),
                    window_id: None,
                    layer_surface: None,
                });
            }
            return None;
        }

        let layers = layer_map_for_output(&output);

        for layer_kind in [WlrLayer::Overlay, WlrLayer::Top] {
            if let Some(hit) = hit_test_layer(&layers, layer_kind, local_pos, out_geo.loc) {
                return Some(hit);
            }
        }

        let out_id = kanso_core::OutputId::new(output.name());
        for id in self.wm.render_order_for_output(&out_id).into_iter().rev() {
            let Some(win) = self.windows.get(&id) else {
                continue;
            };
            let Some(win_loc) = self.space.element_location(&win.window) else {
                continue;
            };
            let render_loc = win_loc - win.window.geometry().loc;
            if let Some((surf, surf_loc)) = win
                .window
                .surface_under(pos - render_loc.to_f64(), WindowSurfaceType::ALL)
            {
                return Some(SurfaceHit {
                    target: FocusTarget(surf),
                    surface_loc: (surf_loc + render_loc).to_f64(),
                    window_id: Some(id),
                    layer_surface: None,
                });
            }
        }

        for layer_kind in [WlrLayer::Bottom, WlrLayer::Background] {
            if let Some(hit) = hit_test_layer(&layers, layer_kind, local_pos, out_geo.loc) {
                return Some(hit);
            }
        }

        None
    }

    /// Find any exclusive-keyboard `Overlay` or `Top` layer surface currently demanding focus.
    pub fn exclusive_keyboard_layer(&self) -> Option<LayerSurface> {
        for layer_kind in [WlrLayer::Overlay, WlrLayer::Top] {
            for mo in &self.outputs {
                if !mo.enabled {
                    continue;
                }
                let map = layer_map_for_output(&mo.output);
                for layer in map.layers_on(layer_kind).rev() {
                    let is_exclusive = layer.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive;
                    if is_exclusive {
                        return Some((*layer).clone());
                    }
                }
            }
        }
        None
    }
}

fn hit_test_layer(
    layers: &smithay::desktop::LayerMap,
    kind: WlrLayer,
    local_pos: Point<f64, Logical>,
    out_loc: Point<i32, Logical>,
) -> Option<SurfaceHit> {
    for layer in layers.layers_on(kind).rev() {
        let Some(layer_geo) = layers.layer_geometry(layer) else {
            continue;
        };
        if let Some((surf, surf_loc)) =
            layer.surface_under(local_pos - layer_geo.loc.to_f64(), WindowSurfaceType::ALL)
        {
            return Some(SurfaceHit {
                target: FocusTarget(surf),
                surface_loc: (surf_loc + layer_geo.loc + out_loc).to_f64(),
                window_id: None,
                layer_surface: Some((*layer).clone()),
            });
        }
    }
    None
}
