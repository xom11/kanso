use input::{AccelProfile, Device as LibinputDevice, ScrollMethod as LibinputScrollMethod};
use kanso_config::{ActionConfig, InputConfig, ScrollMethod};
use kanso_core::{LogicalRect, OutputId, WindowId};
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event as _, GestureBeginEvent as _,
    GestureEndEvent as _, GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _, InputBackend,
    InputEvent, InputTime, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
    PointerMotionEvent, Switch, SwitchState, SwitchToggleEvent, TouchEvent,
};
use smithay::desktop::{layer_map_for_output, WindowSurfaceType};
use smithay::input::keyboard::{
    keysyms, FilterResult, KeyboardSource, Keycode, KeymapFile, KeysymHandle, ModifiersState,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
    GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
    GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData as PointerGrabStartData,
    MotionEvent, PointerGrab, PointerInnerHandle, RelativeMotionEvent,
};
use smithay::input::touch::{DownEvent, MotionEvent as TouchMotion, UpEvent};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{Logical, Point, Serial, Size, SERIAL_COUNTER};
use smithay::wayland::compositor::{get_parent, with_states};
use smithay::wayland::input_method::InputMethodSeat;
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
use smithay::wayland::shell::xdg::SurfaceCachedState;
use smithay::wayland::virtual_keyboard::{
    VirtualKeyboardBackend, VirtualKeyboardHandler, VirtualKeyboardSpecialEvent,
};
use tracing::warn;

use super::backend::BackendOps;
use super::focus::FocusTarget;
use super::keybinds::KeyFilterDecision;
use super::state::KansoState;
use super::virtual_pointer::{compute_absolute_position, VirtualPointerHandler};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

/// Tracks which device currently owns the seat's active XKB keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeymapOwner {
    #[default]
    Physical,
    Virtual(ObjectIdKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectIdKey(u32);

/// Apply `[input]` libinput device parameters (touchpad + pointer) cleanly.
pub fn apply_libinput_config(device: &mut LibinputDevice, cfg: &InputConfig) {
    if !device.has_capability(input::DeviceCapability::Pointer) {
        return;
    }

    let is_touchpad = device.config_tap_finger_count() > 0;
    if is_touchpad {
        let _ = device.config_tap_set_enabled(cfg.touchpad.tap);
        let _ = device.config_dwt_set_enabled(cfg.touchpad.disable_while_typing);
        let _ = device.config_middle_emulation_set_enabled(cfg.touchpad.middle_emulation);
        let _ = device.config_scroll_set_natural_scroll_enabled(cfg.touchpad.natural_scroll);
        let scroll_method = match cfg.touchpad.scroll_method {
            ScrollMethod::TwoFinger => LibinputScrollMethod::TwoFinger,
            ScrollMethod::Edge => LibinputScrollMethod::Edge,
            ScrollMethod::None => LibinputScrollMethod::NoScroll,
        };
        let _ = device.config_scroll_set_method(scroll_method);
        if device.config_accel_is_available() {
            let _ = device.config_accel_set_profile(AccelProfile::Adaptive);
            let _ = device.config_accel_set_speed(cfg.touchpad.accel_speed);
        }
    } else if device.config_accel_is_available() {
        let _ = device.config_accel_set_speed(cfg.pointer.accel_speed);
    }
}

impl<B: BackendOps + 'static> KansoState<B> {
    /// Ensure the seat keyboard currently has the configured physical keymap active.
    pub fn ensure_physical_keymap_active(&mut self) {
        if self.active_keymap_owner == KeymapOwner::Physical {
            return;
        }
        let Some(physical_km) = self.physical_keymap.clone() else {
            self.active_keymap_owner = KeymapOwner::Physical;
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.keymap_file().id() != physical_km.id() {
            if let Err(err) = keyboard.set_keymap_from_keymap_file(self, physical_km) {
                warn!(?err, "failed restoring physical seat keymap");
                return;
            }
        }
        self.active_keymap_owner = KeymapOwner::Physical;
    }

    /// Activate a client-provided virtual keyboard keymap (or physical seat keymap for `no_keymap`).
    fn activate_virtual_keymap(&mut self, owner: KeymapOwner, keymap: Option<KeymapFile>) {
        match keymap {
            Some(km) => {
                if self
                    .physical_keymap
                    .as_ref()
                    .is_some_and(|physical_km| physical_km.id() == km.id())
                {
                    self.ensure_physical_keymap_active();
                    return;
                }
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                if self.active_keymap_owner == owner && keyboard.keymap_file().id() == km.id() {
                    return;
                }
                if keyboard.keymap_file().id() != km.id() {
                    if let Err(err) = keyboard.set_keymap_from_keymap_file(self, km) {
                        warn!(?err, "failed activating virtual keyboard keymap");
                        return;
                    }
                }
                self.active_keymap_owner = owner;
            }
            None => {
                self.ensure_physical_keymap_active();
            }
        }
    }

    /// Check whether keyboard shortcuts are currently inhibited on the focused surface.
    fn shortcuts_inhibited(&self) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        let Some(focus) = keyboard.current_focus() else {
            return false;
        };
        let Some(surface) = focus.wl_surface() else {
            return false;
        };
        self.seat
            .keyboard_shortcuts_inhibitor_for_surface(&surface)
            .is_some_and(|inhibitor| inhibitor.is_active())
    }

    fn handle_key_filter(
        &mut self,
        keycode: Keycode,
        key_state: KeyState,
        mods: &ModifiersState,
        handle: &KeysymHandle<'_>,
        is_physical: bool,
    ) -> FilterResult<Vec<ActionConfig>> {
        if is_physical && key_state == KeyState::Pressed {
            let sym = handle.modified_sym();
            let raw_sym = sym.raw();
            if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw_sym) {
                let vt = (raw_sym - keysyms::KEY_XF86Switch_VT_1 + 1) as i32;
                self.backend.change_vt(vt);
                return FilterResult::Intercept(Vec::new());
            }
        }

        if self.is_session_locked() {
            return FilterResult::Forward;
        }

        let inhibited = self.shortcuts_inhibited();
        let mut tracker = std::mem::take(&mut self.keybind_tracker);
        let decision = tracker.evaluate(self, keycode, key_state, mods, handle, inhibited);
        self.keybind_tracker = tracker;

        match decision {
            KeyFilterDecision::Forward => FilterResult::Forward,
            KeyFilterDecision::Intercept(actions) => FilterResult::Intercept(actions),
        }
    }

    /// Handle a physical seat key press/release through the keybind filter and forward to focus/grab.
    pub(crate) fn handle_physical_key(
        &mut self,
        keycode: Keycode,
        key_state: KeyState,
        serial: Serial,
        time: InputTime,
    ) {
        self.notify_user_activity();
        self.ensure_physical_keymap_active();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let Some((filter_result, mods_changed)) = keyboard.input_intercept(
            KeyboardSource::MAIN,
            self,
            keycode,
            key_state,
            |data, mods, handle| data.handle_key_filter(keycode, key_state, mods, &handle, true),
        ) else {
            return;
        };

        match filter_result {
            FilterResult::Intercept(actions) => {
                if mods_changed {
                    keyboard.advertise_modifier_state(self);
                }
                self.execute_keybind_actions(actions);
            }
            FilterResult::Forward => {
                keyboard.input_forward(self, keycode, key_state, serial, time, mods_changed);
            }
        }
    }

    /// Process any backend [`InputEvent`].
    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event } => {
                self.handle_physical_key(
                    event.key_code(),
                    event.state(),
                    SERIAL_COUNTER.next_serial(),
                    event.time(),
                );
            }
            InputEvent::PointerMotion { event } => {
                self.notify_user_activity();
                let delta = event.delta();
                let delta_unaccel = event.delta_unaccel();
                let time = event.time();
                let cur = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or_default();
                let next_pos = self.clamp_pointer_to_outputs(cur + delta);
                self.move_pointer_to(next_pos, delta, delta_unaccel, time);
            }
            InputEvent::PointerMotionAbsolute { event } => {
                self.notify_user_activity();
                let Some((origin, total_size)) = self.enabled_outputs_bounding_rect() else {
                    return;
                };
                let pos = event.position_transformed(total_size) + origin.to_f64();
                let clamped = self.clamp_pointer_to_outputs(pos);
                let cur = self
                    .seat
                    .get_pointer()
                    .map(|p| p.current_location())
                    .unwrap_or(clamped);
                let delta = clamped - cur;
                self.move_pointer_to(clamped, delta, delta, event.time());
            }
            InputEvent::PointerButton { event } => {
                self.notify_user_activity();
                let button = event.button_code();
                let btn_state = event.state();
                let serial = SERIAL_COUNTER.next_serial();
                let time = event.time();
                self.handle_pointer_button(button, btn_state, serial, time);
            }
            InputEvent::PointerAxis { event } => {
                self.notify_user_activity();
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                let source = event.source();
                let horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
                    event.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.0
                });
                let vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
                    event.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.0
                });
                let horizontal_discrete = event.amount_v120(Axis::Horizontal);
                let vertical_discrete = event.amount_v120(Axis::Vertical);

                let mut frame = AxisFrame::new(event.time()).source(source);
                if horizontal_amount != 0.0 {
                    frame = frame
                        .relative_direction(
                            Axis::Horizontal,
                            event.relative_direction(Axis::Horizontal),
                        )
                        .value(Axis::Horizontal, horizontal_amount);
                    if let Some(discrete) = horizontal_discrete {
                        frame = frame.v120(Axis::Horizontal, discrete as i32);
                    }
                }
                if vertical_amount != 0.0 {
                    frame = frame
                        .relative_direction(
                            Axis::Vertical,
                            event.relative_direction(Axis::Vertical),
                        )
                        .value(Axis::Vertical, vertical_amount);
                    if let Some(discrete) = vertical_discrete {
                        frame = frame.v120(Axis::Vertical, discrete as i32);
                    }
                }
                if source == AxisSource::Finger {
                    if event.amount(Axis::Horizontal) == Some(0.0) {
                        frame = frame.stop(Axis::Horizontal);
                    }
                    if event.amount(Axis::Vertical) == Some(0.0) {
                        frame = frame.stop(Axis::Vertical);
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            InputEvent::GestureSwipeBegin { event } => {
                self.notify_user_activity();
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_swipe_begin(
                        self,
                        &GestureSwipeBeginEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GestureSwipeUpdate { event } => {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_swipe_update(
                        self,
                        &GestureSwipeUpdateEvent {
                            time: event.time(),
                            delta: event.delta(),
                        },
                    );
                }
            }
            InputEvent::GestureSwipeEnd { event } => {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_swipe_end(
                        self,
                        &GestureSwipeEndEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchBegin { event } => {
                self.notify_user_activity();
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_pinch_begin(
                        self,
                        &GesturePinchBeginEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchUpdate { event } => {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_pinch_update(
                        self,
                        &GesturePinchUpdateEvent {
                            time: event.time(),
                            delta: event.delta(),
                            scale: event.scale(),
                            rotation: event.rotation(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchEnd { event } => {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_pinch_end(
                        self,
                        &GesturePinchEndEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
            }
            InputEvent::GestureHoldBegin { event } => {
                self.notify_user_activity();
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_hold_begin(
                        self,
                        &GestureHoldBeginEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GestureHoldEnd { event } => {
                if let Some(pointer) = self.seat.get_pointer() {
                    pointer.gesture_hold_end(
                        self,
                        &GestureHoldEndEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
            }
            InputEvent::TouchDown { event } => {
                self.notify_user_activity();
                let Some(pos) = self.touch_position_transformed(&event) else {
                    return;
                };
                let serial = SERIAL_COUNTER.next_serial();
                self.update_focus_at(pos, serial);
                let under = self.surface_under(pos).map(|h| (h.target, h.surface_loc));
                if let Some(touch) = self.seat.get_touch() {
                    touch.down(
                        self,
                        under,
                        &DownEvent {
                            slot: event.slot(),
                            location: pos,
                            serial,
                            time: event.time(),
                        },
                    );
                }
            }
            InputEvent::TouchUp { event } => {
                self.notify_user_activity();
                if let Some(touch) = self.seat.get_touch() {
                    touch.up(
                        self,
                        &UpEvent {
                            slot: event.slot(),
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time(),
                        },
                    );
                }
            }
            InputEvent::TouchMotion { event } => {
                self.notify_user_activity();
                let Some(pos) = self.touch_position_transformed(&event) else {
                    return;
                };
                let under = self.surface_under(pos).map(|h| (h.target, h.surface_loc));
                if let Some(touch) = self.seat.get_touch() {
                    touch.motion(
                        self,
                        under,
                        &TouchMotion {
                            slot: event.slot(),
                            location: pos,
                            time: event.time(),
                        },
                    );
                }
            }
            InputEvent::TouchCancel { .. } => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.cancel(self);
                }
            }
            InputEvent::TouchFrame { .. } => {
                if let Some(touch) = self.seat.get_touch() {
                    touch.frame(self);
                }
            }
            InputEvent::SwitchToggle { event } => {
                if let Some(Switch::Lid) = event.switch() {
                    let closed = event.state() == SwitchState::On;
                    self.handle_lid_switch(closed);
                }
            }
            _ => {}
        }
    }

    /// Update lid-switch state, recompute output layout, and wake displays when the lid opens.
    pub(crate) fn handle_lid_switch(&mut self, closed: bool) {
        if self.lid_closed != closed {
            self.lid_closed = closed;
            self.recompute_output_layout();
            if !closed {
                self.notify_user_activity();
            }
        }
    }

    fn enabled_outputs_bounding_rect(&self) -> Option<(Point<i32, Logical>, Size<i32, Logical>)> {
        let rects: Vec<kanso_core::LogicalRect> = self
            .outputs
            .iter()
            .filter(|mo| mo.enabled)
            .map(|mo| self.output_logical_rect(&mo.output))
            .collect();
        bounding_rect_for_outputs(&rects)
    }

    fn touch_target_output(&self) -> Option<Output> {
        self.outputs
            .iter()
            .find(|mo| mo.enabled && mo.is_internal)
            .map(|mo| mo.output.clone())
            .or_else(|| self.primary_enabled_output())
    }

    fn touch_position_transformed<I: InputBackend, E: TouchEvent<I> + AbsolutePositionEvent<I>>(
        &self,
        event: &E,
    ) -> Option<Point<f64, Logical>> {
        let output = self.touch_target_output()?;
        let out_rect = self.output_logical_rect(&output);
        let size: Size<i32, Logical> = (
            out_rect.width.round().max(1.0) as i32,
            out_rect.height.round().max(1.0) as i32,
        )
            .into();
        Some(event.position_transformed(size) + Point::from((out_rect.x, out_rect.y)))
    }

    pub(crate) fn handle_pointer_button(
        &mut self,
        button: u32,
        btn_state: ButtonState,
        serial: Serial,
        time: InputTime,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let pos = pointer.current_location();
        let was_grabbed = pointer.is_grabbed();

        if btn_state == ButtonState::Pressed {
            let super_held = self
                .seat
                .get_keyboard()
                .map(|kb| kb.modifier_state().logo)
                .unwrap_or(false);

            if !self.is_session_locked()
                && super_held
                && (button == BTN_LEFT || button == BTN_RIGHT)
            {
                if let Some(hit) = self.surface_under(pos) {
                    if let Some(win_id) = hit.window_id {
                        self.on_demand_layer_focus = None;
                        self.focus_and_raise_window(win_id, serial);
                        if !pointer.is_grabbed() {
                            let start_data = PointerGrabStartData {
                                focus: None,
                                button,
                                location: pos,
                            };
                            if button == BTN_LEFT {
                                self.start_pointer_move_grab(win_id, &pointer, start_data, serial);
                            } else {
                                let edge = self
                                    .wm
                                    .window(win_id)
                                    .map(|w| {
                                        let cx = w.rect.x + w.rect.width * 0.5;
                                        let cy = w.rect.y + w.rect.height * 0.5;
                                        match (pos.x < cx, pos.y < cy) {
                                            (true, true) => xdg_toplevel::ResizeEdge::TopLeft,
                                            (false, true) => xdg_toplevel::ResizeEdge::TopRight,
                                            (true, false) => xdg_toplevel::ResizeEdge::BottomLeft,
                                            (false, false) => xdg_toplevel::ResizeEdge::BottomRight,
                                        }
                                    })
                                    .unwrap_or(xdg_toplevel::ResizeEdge::BottomRight);
                                self.start_pointer_resize_grab(
                                    win_id, edge, &pointer, start_data, serial,
                                );
                            }
                            return;
                        }
                    }
                }
            }

            self.update_focus_at(pos, serial);
        }

        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: btn_state,
                serial,
                time,
            },
        );
        pointer.frame(self);
        if was_grabbed && !pointer.is_grabbed() {
            self.refresh_popup_grab();
            self.update_pointer_focus();
            if btn_state == ButtonState::Pressed {
                self.update_focus_at(pos, serial);
            }
        }
        if let Some(out) = self.output_at(pos) {
            self.backend.request_redraw_output(&out);
        } else {
            self.backend.request_redraw();
        }
    }

    fn move_pointer_to(
        &mut self,
        next_pos: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        delta_unaccel: Point<f64, Logical>,
        time: InputTime,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };

        let mut locked_or_confined = false;
        let mut confined_location = next_pos;

        if !self.is_session_locked() {
            if let Some(current_focus) = pointer.current_focus() {
                if let Some(wl_surf) = current_focus.wl_surface() {
                    let surface_bounds = self.focused_surface_rect(&wl_surf);
                    let focus_origin = self
                        .surface_under(pointer.current_location())
                        .filter(|h| h.target.wl_surface().as_deref() == Some(&*wl_surf))
                        .map(|h| h.surface_loc)
                        .or_else(|| surface_bounds.map(|r| Point::from((r.x, r.y))))
                        .unwrap_or_default();
                    with_pointer_constraint(&wl_surf, &pointer, |constraint| {
                        let Some(c) = constraint else {
                            return;
                        };
                        if !c.is_active() {
                            c.activate();
                        }
                        match &*c {
                            PointerConstraint::Locked(_) => {
                                locked_or_confined = true;
                            }
                            PointerConstraint::Confined(confined) => {
                                if let Some(region) = confined.region() {
                                    let rel = next_pos - focus_origin;
                                    if !region.contains(rel.to_i32_floor()) {
                                        confined_location = pointer.current_location();
                                    }
                                } else if let Some(bounds) = surface_bounds {
                                    let max_x = (bounds.x + bounds.width - 1.0).max(bounds.x);
                                    let max_y = (bounds.y + bounds.height - 1.0).max(bounds.y);
                                    confined_location = Point::from((
                                        next_pos.x.clamp(bounds.x, max_x),
                                        next_pos.y.clamp(bounds.y, max_y),
                                    ));
                                }
                            }
                        }
                    });
                }
            }
        }

        let target_pos = if locked_or_confined {
            pointer.current_location()
        } else {
            confined_location
        };

        let prev_pos = pointer.current_location();
        let serial = SERIAL_COUNTER.next_serial();
        let under = self
            .surface_under(target_pos)
            .map(|h| (h.target, h.surface_loc));
        self.last_pointer_hover = under
            .as_ref()
            .map(|(target, surface_loc)| (target.0.id(), target_pos - *surface_loc));
        pointer.motion(
            self,
            under.clone(),
            &MotionEvent {
                location: target_pos,
                serial,
                time,
            },
        );
        pointer.relative_motion(
            self,
            under,
            &RelativeMotionEvent {
                delta,
                delta_unaccel,
                time,
            },
        );
        pointer.frame(self);
        let prev_out = self.output_at(prev_pos);
        let next_out = self.output_at(target_pos);
        if let Some(ref out) = next_out {
            self.backend.request_redraw_output(out);
        }
        if let Some(ref out) = prev_out {
            if next_out.as_ref() != Some(out) {
                self.backend.request_redraw_output(out);
            }
        }
        if prev_out.is_none() && next_out.is_none() {
            self.backend.request_redraw();
        }
    }

    fn focused_surface_rect(&self, wl_surf: &WlSurface) -> Option<LogicalRect> {
        let mut root = wl_surf.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }
        if let Some(win_id) = self.surface_to_window.get(&root.id()).copied() {
            if let Some(w) = self.wm.window(win_id) {
                return Some(w.rect);
            }
        }
        for mo in &self.outputs {
            if !mo.enabled {
                continue;
            }
            let out_loc = self
                .space
                .output_geometry(&mo.output)
                .map(|g| g.loc)
                .unwrap_or_else(|| mo.output.current_location());
            let map = layer_map_for_output(&mo.output);
            if let Some(layer) = map.layer_for_surface(
                wl_surf,
                WindowSurfaceType::TOPLEVEL | WindowSurfaceType::SUBSURFACE,
            ) {
                if let Some(geo) = map.layer_geometry(layer) {
                    return Some(LogicalRect::new(
                        (out_loc.x + geo.loc.x) as f64,
                        (out_loc.y + geo.loc.y) as f64,
                        geo.size.w.max(1) as f64,
                        geo.size.h.max(1) as f64,
                    ));
                }
            }
        }
        None
    }

    /// Synchronize pointer hover focus to whichever surface currently lies under the cursor.
    pub fn update_pointer_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        let pos = pointer.current_location();
        let under = self.surface_under(pos).map(|h| (h.target, h.surface_loc));
        let current_focus = pointer.current_focus();
        let unchanged = match (&under, &current_focus) {
            (None, None) => true,
            (Some((target, surface_loc)), Some(cur)) if target == cur => {
                let local = pos - *surface_loc;
                self.last_pointer_hover.as_ref().is_some_and(|(id, prev)| {
                    *id == target.0.id()
                        && prev.x.to_bits() == local.x.to_bits()
                        && prev.y.to_bits() == local.y.to_bits()
                })
            }
            _ => false,
        };
        if unchanged {
            return;
        }
        self.last_pointer_hover = under
            .as_ref()
            .map(|(target, surface_loc)| (target.0.id(), pos - *surface_loc));
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time,
            },
        );
        pointer.frame(self);
    }

    /// Schedule a deferred pointer-focus resync on the next idle tick so callers holding
    /// internal Smithay pointer/grab locks never re-enter `PointerHandle`.
    pub fn schedule_pointer_focus_update(&mut self) {
        if self.pointer_focus_dirty {
            return;
        }
        self.pointer_focus_dirty = true;
        self.handle.insert_idle(|state| {
            state.pointer_focus_dirty = false;
            state.update_pointer_focus();
        });
    }

    fn update_focus_at(&mut self, pos: Point<f64, Logical>, serial: Serial) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if pointer.is_grabbed() {
            return;
        }
        let Some(hit) = self.surface_under(pos) else {
            return;
        };
        if let Some(win_id) = hit.window_id {
            self.on_demand_layer_focus = None;
            self.focus_and_raise_window(win_id, serial);
            return;
        }
        if let Some(layer) = hit.layer_surface {
            if layer.can_receive_keyboard_focus() {
                if layer.cached_state().keyboard_interactivity == KeyboardInteractivity::OnDemand {
                    self.on_demand_layer_focus = Some(layer);
                }
                self.sync_wm_to_wayland();
            } else if self.on_demand_layer_focus.take().is_some() {
                self.sync_wm_to_wayland();
            }
            return;
        }
        if self.is_session_locked() {
            if let Some(keyboard) = self.seat.get_keyboard() {
                keyboard.set_focus(self, Some(hit.target), serial);
            }
        }
    }

    pub fn focus_and_raise_window(&mut self, id: WindowId, _serial: Serial) {
        if self.is_session_locked() {
            return;
        }
        self.on_demand_layer_focus = None;
        if let Err(err) = self.wm.focus_window(id) {
            warn!(?err, "failed focusing window");
            return;
        }
        self.sync_wm_to_wayland();
    }

    fn clamp_pointer_to_outputs(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        let mut rects = self
            .outputs
            .iter()
            .filter(|o| o.enabled)
            .filter_map(|o| self.space.output_geometry(&o.output))
            .peekable();
        if rects.peek().is_none() {
            return pos;
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for r in rects {
            min_x = min_x.min(r.loc.x as f64);
            min_y = min_y.min(r.loc.y as f64);
            max_x = max_x.max((r.loc.x + r.size.w - 1) as f64);
            max_y = max_y.max((r.loc.y + r.size.h - 1) as f64);
        }
        Point::from((pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y)))
    }

    pub fn start_pointer_move_grab(
        &mut self,
        window_id: WindowId,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        start_data: PointerGrabStartData<Self>,
        serial: Serial,
    ) {
        if self.is_session_locked() {
            return;
        }
        let Some(win_state) = self.wm.window(window_id) else {
            return;
        };
        if win_state.fullscreen {
            return;
        }
        let initial_rect = win_state.rect;
        self.dismiss_active_popup_grab();
        let grab = PointerMoveWindowGrab {
            start_data,
            window_id,
            initial_rect,
        };
        self.last_pointer_hover = None;
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    pub fn start_pointer_resize_grab(
        &mut self,
        window_id: WindowId,
        edges: xdg_toplevel::ResizeEdge,
        pointer: &smithay::input::pointer::PointerHandle<Self>,
        start_data: PointerGrabStartData<Self>,
        serial: Serial,
    ) {
        if self.is_session_locked() {
            return;
        }
        let Some(win_state) = self.wm.window(window_id) else {
            return;
        };
        if win_state.fullscreen {
            return;
        }
        let initial_rect = win_state.rect;
        self.dismiss_active_popup_grab();
        if let Some(managed) = self.windows.get(&window_id) {
            managed.toplevel.with_pending_state(|s| {
                s.states.set(xdg_toplevel::State::Resizing);
            });
            managed.toplevel.send_pending_configure();
        }
        let grab = PointerResizeWindowGrab {
            start_data,
            window_id,
            edges,
            initial_rect,
        };
        self.last_pointer_hover = None;
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }
}

impl<B: BackendOps + 'static> VirtualKeyboardHandler for KansoState<B> {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        if self.is_session_locked() {
            if let InputEvent::DeviceRemoved { device } = event {
                let owner = KeymapOwner::from_virtual_device(&device);
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.release_source(self, device.source());
                }
                if self.active_keymap_owner == owner {
                    self.ensure_physical_keymap_active();
                }
            }
            return;
        }
        match event {
            InputEvent::DeviceAdded { .. } => {}
            InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                let owner = KeymapOwner::from_virtual_device(&device);
                if self.active_keymap_owner == owner {
                    self.activate_virtual_keymap(owner, device.keymap());
                }
            }
            InputEvent::Keyboard { event } => {
                self.notify_user_activity();
                let device = event.device();
                let owner = KeymapOwner::from_virtual_device(&device);
                self.activate_virtual_keymap(owner, device.keymap());

                let keycode = event.key_code();
                let key_state = event.state();
                let time = event.time();
                let serial = SERIAL_COUNTER.next_serial();
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };

                let grab_client = self.seat.input_method().keyboard_grab_client();
                let from_grabbing_ime = grab_client.is_some() && grab_client == device.client();

                // Forward keys from the grabbing IME's own virtual keyboard directly to the
                // focused client bypassing the grab AND without registering `device.source()`
                // in `key_sources` (otherwise releasing the physical key while the IME virtual
                // key is held swallows the physical release and triggers infinite auto-repeat).
                if from_grabbing_ime {
                    keyboard
                        .input_forward_bypassing_grab(self, keycode, key_state, serial, time, true);
                    return;
                }

                let Some((filter_result, mods_changed)) = keyboard.input_intercept(
                    device.source(),
                    self,
                    keycode,
                    key_state,
                    |data, mods, handle| {
                        data.handle_key_filter(keycode, key_state, mods, &handle, false)
                    },
                ) else {
                    return;
                };

                if let FilterResult::Intercept(actions) = filter_result {
                    if mods_changed {
                        keyboard.advertise_modifier_state(self);
                    }
                    self.execute_keybind_actions(actions);
                    return;
                }

                // Always bypass `zwp_input_method_keyboard_grab_v2` for virtual keyboard
                // events when an IME grab is active so wtype/dictation never loop.
                if self.seat.input_method().keyboard_grabbed() {
                    keyboard
                        .input_forward_bypassing_grab(self, keycode, key_state, serial, time, true);
                } else {
                    keyboard.input_forward(self, keycode, key_state, serial, time, mods_changed);
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                device,
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
            }) => {
                let owner = KeymapOwner::from_virtual_device(&device);
                self.activate_virtual_keymap(owner, device.keymap());
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.with_xkb_state(self, |mut ctx| {
                        ctx.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                    });
                }
            }
            InputEvent::DeviceRemoved { device } => {
                let owner = KeymapOwner::from_virtual_device(&device);
                if let Some(keyboard) = self.seat.get_keyboard() {
                    keyboard.release_source(self, device.source());
                }
                if self.active_keymap_owner == owner {
                    self.ensure_physical_keymap_active();
                }
            }
            _ => {}
        }
    }
}

impl<B: BackendOps + 'static> VirtualPointerHandler for KansoState<B> {
    fn virtual_pointer_motion(&mut self, delta: Point<f64, Logical>, time: InputTime) {
        if self.is_session_locked() {
            return;
        }
        self.notify_user_activity();
        let cur = self
            .seat
            .get_pointer()
            .map(|p| p.current_location())
            .unwrap_or_default();
        let next_pos = self.clamp_pointer_to_outputs(cur + delta);
        self.move_pointer_to(next_pos, delta, delta, time);
    }

    fn virtual_pointer_motion_absolute(
        &mut self,
        output: Option<&Output>,
        x: u32,
        y: u32,
        x_extent: u32,
        y_extent: u32,
        time: InputTime,
    ) {
        if self.is_session_locked() {
            return;
        }
        self.notify_user_activity();
        let bounds = output
            .filter(|out| {
                self.outputs
                    .iter()
                    .any(|mo| mo.enabled && &mo.output == *out)
            })
            .map(|out| {
                let rect = self.output_logical_rect(out);
                (
                    Point::from((rect.x, rect.y)),
                    Size::from((rect.width, rect.height)),
                )
            })
            .or_else(|| {
                self.enabled_outputs_bounding_rect().map(|(origin, size)| {
                    (
                        Point::from((f64::from(origin.x), f64::from(origin.y))),
                        Size::from((f64::from(size.w), f64::from(size.h))),
                    )
                })
            });
        let Some((origin, size)) = bounds else {
            return;
        };
        let Some(pos) = compute_absolute_position(x, y, x_extent, y_extent, origin, size) else {
            return;
        };
        let clamped = self.clamp_pointer_to_outputs(pos);
        let cur = self
            .seat
            .get_pointer()
            .map(|p| p.current_location())
            .unwrap_or(clamped);
        let delta = clamped - cur;
        self.move_pointer_to(clamped, delta, delta, time);
    }

    fn virtual_pointer_button(&mut self, button: u32, state: ButtonState, time: InputTime) {
        if self.is_session_locked() {
            return;
        }
        self.notify_user_activity();
        self.handle_pointer_button(button, state, SERIAL_COUNTER.next_serial(), time);
    }

    fn virtual_pointer_axis(&mut self, frame: AxisFrame) {
        if self.is_session_locked() {
            return;
        }
        self.notify_user_activity();
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.axis(self, frame);
        }
    }

    fn virtual_pointer_frame(&mut self) {
        if self.is_session_locked() {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.frame(self);
        }
    }
}

// Hash-based stable identifier for virtual keyboard devices without accessing private fields.
impl KeymapOwner {
    pub fn from_virtual_device(
        device: &smithay::wayland::virtual_keyboard::VirtualKeyboardDevice,
    ) -> Self {
        use std::hash::{Hash, Hasher};
        struct Fnv(u64);
        impl Hasher for Fnv {
            fn finish(&self) -> u64 {
                self.0
            }
            fn write(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 ^= u64::from(b);
                    self.0 = self.0.wrapping_mul(0x100000001b3);
                }
            }
        }
        let mut h = Fnv(0xcbf29ce484222325);
        device.hash(&mut h);
        let raw = h.finish();
        Self::Virtual(ObjectIdKey((raw ^ (raw >> 32)) as u32))
    }
}

/// Interactive pointer move grab updating `StackingManager::move_window`.
pub struct PointerMoveWindowGrab<B: BackendOps + 'static> {
    start_data: PointerGrabStartData<KansoState<B>>,
    window_id: WindowId,
    initial_rect: LogicalRect,
}

impl<B: BackendOps + 'static> PointerGrab<KansoState<B>> for PointerMoveWindowGrab<B> {
    fn motion(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        _focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        if !data.windows.contains_key(&self.window_id) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        handle.motion(data, None, event);
        let delta = event.location - self.start_data.location;
        let new_rect = LogicalRect::new(
            self.initial_rect.x + delta.x,
            self.initial_rect.y + delta.y,
            self.initial_rect.width,
            self.initial_rect.height,
        );
        if data.wm.move_window(self.window_id, new_rect).is_ok() {
            if let Some(output) = data.output_at(event.location) {
                let _ = data
                    .wm
                    .set_window_output(self.window_id, OutputId::new(output.name()));
            }
            data.sync_wm_to_wayland();
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<KansoState<B>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut KansoState<B>) {
        data.schedule_pointer_focus_update();
    }
}

fn clamp_dim(val: f64, min: f64, max: Option<f64>) -> f64 {
    max.map_or_else(|| val.max(min), |m| val.clamp(min, m))
}

/// Interactive pointer resize grab updating `StackingManager::resize_window`.
pub struct PointerResizeWindowGrab<B: BackendOps + 'static> {
    start_data: PointerGrabStartData<KansoState<B>>,
    window_id: WindowId,
    edges: xdg_toplevel::ResizeEdge,
    initial_rect: LogicalRect,
}

impl<B: BackendOps + 'static> PointerGrab<KansoState<B>> for PointerResizeWindowGrab<B> {
    fn motion(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        _focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        if !data.windows.contains_key(&self.window_id) {
            handle.unset_grab(self, data, event.serial, event.time, true);
            return;
        }
        handle.motion(data, None, event);
        let delta = event.location - self.start_data.location;
        let (min_w, min_h, max_w, max_h) = data
            .windows
            .get(&self.window_id)
            .map(|managed| {
                with_states(managed.toplevel.wl_surface(), |states| {
                    let mut cached_guard = states.cached_state.get::<SurfaceCachedState>();
                    let cached = cached_guard.current();
                    let min_w = f64::from(cached.min_size.w).max(120.0);
                    let min_h = f64::from(cached.min_size.h).max(80.0);
                    let max_w =
                        (cached.max_size.w > 0).then(|| f64::from(cached.max_size.w).max(min_w));
                    let max_h =
                        (cached.max_size.h > 0).then(|| f64::from(cached.max_size.h).max(min_h));
                    (min_w, min_h, max_w, max_h)
                })
            })
            .unwrap_or((120.0, 80.0, None, None));

        let mut x = self.initial_rect.x;
        let mut y = self.initial_rect.y;
        let mut w = self.initial_rect.width;
        let mut h = self.initial_rect.height;

        let resize_left = matches!(
            self.edges,
            xdg_toplevel::ResizeEdge::Left
                | xdg_toplevel::ResizeEdge::TopLeft
                | xdg_toplevel::ResizeEdge::BottomLeft
        );
        let resize_right = matches!(
            self.edges,
            xdg_toplevel::ResizeEdge::Right
                | xdg_toplevel::ResizeEdge::TopRight
                | xdg_toplevel::ResizeEdge::BottomRight
        );
        let resize_top = matches!(
            self.edges,
            xdg_toplevel::ResizeEdge::Top
                | xdg_toplevel::ResizeEdge::TopLeft
                | xdg_toplevel::ResizeEdge::TopRight
        );
        let resize_bottom = matches!(
            self.edges,
            xdg_toplevel::ResizeEdge::Bottom
                | xdg_toplevel::ResizeEdge::BottomLeft
                | xdg_toplevel::ResizeEdge::BottomRight
        );

        if resize_right {
            w = clamp_dim(self.initial_rect.width + delta.x, min_w, max_w);
        } else if resize_left {
            let new_w = clamp_dim(self.initial_rect.width - delta.x, min_w, max_w);
            x = self.initial_rect.right() - new_w;
            w = new_w;
        }

        if resize_bottom {
            h = clamp_dim(self.initial_rect.height + delta.y, min_h, max_h);
        } else if resize_top {
            let new_h = clamp_dim(self.initial_rect.height - delta.y, min_h, max_h);
            y = self.initial_rect.bottom() - new_h;
            h = new_h;
        }

        let new_rect = LogicalRect::new(x, y, w, h);
        if data.wm.resize_window(self.window_id, new_rect).is_ok() {
            data.sync_wm_to_wayland();
        }
    }

    fn relative_motion(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        focus: Option<(FocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
    ) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut KansoState<B>,
        handle: &mut PointerInnerHandle<'_, KansoState<B>>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<KansoState<B>> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut KansoState<B>) {
        if let Some(managed) = data.windows.get(&self.window_id) {
            managed.toplevel.with_pending_state(|s| {
                s.states.unset(xdg_toplevel::State::Resizing);
            });
            managed.toplevel.send_pending_configure();
        }
        data.schedule_pointer_focus_update();
    }
}

fn bounding_rect_for_outputs(
    rects: &[kanso_core::LogicalRect],
) -> Option<(Point<i32, Logical>, Size<i32, Logical>)> {
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut any = false;
    for r in rects {
        any = true;
        let rx = r.x.round() as i32;
        let ry = r.y.round() as i32;
        let rw = r.width.round().max(1.0) as i32;
        let rh = r.height.round().max(1.0) as i32;
        min_x = min_x.min(rx);
        min_y = min_y.min(ry);
        max_x = max_x.max(rx + rw);
        max_y = max_y.max(ry + rh);
    }
    if !any {
        return None;
    }
    Some((
        Point::from((min_x, min_y)),
        Size::from(((max_x - min_x).max(1), (max_y - min_y).max(1))),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use kanso_core::{ConnectorSnapshot, LogicalRect, PowerEvent, PowerState};
    use smithay::backend::renderer::pixman::PixmanRenderer;
    use smithay::input::keyboard::{
        GrabStartData as KeyboardGrabStartData, KeyboardGrab, KeyboardInnerHandle,
    };
    use smithay::output::Subpixel;
    use smithay::reexports::calloop::EventLoop;
    use smithay::reexports::wayland_server::Display;
    use smithay::utils::Transform;

    use crate::compositor::backend::headless::HeadlessBackend;
    use crate::compositor::render::CursorCache;
    use crate::compositor::state::{build_output_from_snapshot, ManagedOutput};

    struct TestImeGrab {
        start_data: KeyboardGrabStartData<KansoState<HeadlessBackend>>,
        events: Arc<Mutex<Vec<(u32, KeyState)>>>,
    }

    impl KeyboardGrab<KansoState<HeadlessBackend>> for TestImeGrab {
        fn input(
            &mut self,
            _data: &mut KansoState<HeadlessBackend>,
            _handle: &mut KeyboardInnerHandle<'_, KansoState<HeadlessBackend>>,
            keycode: Keycode,
            state: KeyState,
            _modifiers: Option<ModifiersState>,
            _serial: Serial,
            _time: InputTime,
        ) {
            if let Ok(mut log) = self.events.lock() {
                log.push((keycode.raw(), state));
            }
        }

        fn set_focus(
            &mut self,
            data: &mut KansoState<HeadlessBackend>,
            handle: &mut KeyboardInnerHandle<'_, KansoState<HeadlessBackend>>,
            focus: Option<FocusTarget>,
            serial: Serial,
        ) {
            handle.set_focus(data, focus, serial);
        }

        fn start_data(&self) -> &KeyboardGrabStartData<KansoState<HeadlessBackend>> {
            &self.start_data
        }

        fn unset(&mut self, _data: &mut KansoState<HeadlessBackend>) {}
    }

    fn init_test_state() -> Result<KansoState<HeadlessBackend>, String> {
        let event_loop: EventLoop<'static, KansoState<HeadlessBackend>> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let display: Display<KansoState<HeadlessBackend>> =
            Display::new().map_err(|e| e.to_string())?;
        let config = kanso_config::load_from_str("", std::path::Path::new("test.toml"))
            .map_err(|errs| format!("{errs:?}"))?;
        let renderer = PixmanRenderer::new().map_err(|e| e.to_string())?;
        let cursor_cache = CursorCache::new("default", 24);
        KansoState::init(
            display,
            event_loop.handle(),
            HeadlessBackend {
                renderer,
                cursor_cache,
            },
            config,
            None,
            false,
            false,
        )
    }

    #[test]
    fn bounding_rect_for_outputs_spans_multiple_monitors() {
        assert_eq!(bounding_rect_for_outputs(&[]), None);

        let dual = [
            LogicalRect::new(0.0, 0.0, 1536.0, 864.0),
            LogicalRect::new(1536.0, -108.0, 1920.0, 1080.0),
        ];
        assert_eq!(
            bounding_rect_for_outputs(&dual),
            Some((Point::from((0, -108)), Size::from((3456, 1080))))
        );
    }

    #[test]
    fn physical_release_not_swallowed_when_ime_forwards_bypassing_grab() -> Result<(), String> {
        let mut state = init_test_state()?;
        let kb = state
            .seat
            .get_keyboard()
            .ok_or_else(|| "missing seat keyboard".to_string())?;

        let events = Arc::new(Mutex::new(Vec::new()));
        let grab = TestImeGrab {
            start_data: KeyboardGrabStartData { focus: None },
            events: Arc::clone(&events),
        };
        kb.set_grab(&mut state, grab, SERIAL_COUNTER.next_serial());

        let code_a = Keycode::new(38);
        state.handle_physical_key(
            code_a,
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            InputTime::from_millis(10),
        );
        assert!(kb.pressed_keys().contains(&code_a));
        {
            let recorded = events.lock().map_err(|e| e.to_string())?;
            assert_eq!(*recorded, vec![(38, KeyState::Pressed)]);
        }

        // Emulate the grabbing IME forwarding the same key through its virtual keyboard via
        // `input_forward_bypassing_grab`: must neither loop back into the grab nor add a
        // second key source that swallows the subsequent physical release.
        kb.input_forward_bypassing_grab(
            &mut state,
            code_a,
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            InputTime::from_millis(15),
            true,
        );
        {
            let recorded = events.lock().map_err(|e| e.to_string())?;
            assert_eq!(*recorded, vec![(38, KeyState::Pressed)]);
        }

        state.handle_physical_key(
            code_a,
            KeyState::Released,
            SERIAL_COUNTER.next_serial(),
            InputTime::from_millis(20),
        );
        assert!(
            kb.pressed_keys().is_empty(),
            "physical key must not remain pressed after release"
        );
        {
            let recorded = events.lock().map_err(|e| e.to_string())?;
            assert_eq!(
                *recorded,
                vec![(38, KeyState::Pressed), (38, KeyState::Released)],
                "physical key release must reach the active IME keyboard grab"
            );
        }

        // Also verify VT pause / unplug cleanup clears MAIN source cleanly.
        let code_s = Keycode::new(39);
        state.handle_physical_key(
            code_s,
            KeyState::Pressed,
            SERIAL_COUNTER.next_serial(),
            InputTime::from_millis(30),
        );
        assert!(kb.pressed_keys().contains(&code_s));
        kb.release_source(&mut state, KeyboardSource::MAIN);
        assert!(kb.pressed_keys().is_empty());

        Ok(())
    }

    fn push_test_output(
        state: &mut KansoState<HeadlessBackend>,
        name: &str,
        is_internal: bool,
        logical_x: i32,
    ) {
        let snapshot = ConnectorSnapshot {
            name: name.to_string(),
            is_internal,
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_refresh_mhz: 60_000,
        };
        let output = build_output_from_snapshot(
            &snapshot,
            1.0,
            (logical_x, 0).into(),
            (0, 0),
            Subpixel::Unknown,
            Transform::Normal,
        );
        state.space.map_output(&output, (logical_x, 0));
        state.outputs.push(ManagedOutput {
            output,
            global: None,
            enabled: true,
            dpms_on: true,
            is_internal,
            snapshot,
            lock_surface: None,
        });
    }

    #[test]
    fn lid_open_wakes_display_while_lid_close_does_not() -> Result<(), String> {
        let mut state = init_test_state()?;
        push_test_output(&mut state, "eDP-1", true, 0);

        state.handle_power_event(PowerEvent::IdleBlankTimeout);
        assert_eq!(state.power.state(), PowerState::Blanked);
        assert!(!state.power.is_dpms_on());
        assert!(!state.outputs[0].dpms_on);

        // Closing the lid must update lid_closed without waking a blanked display.
        state.handle_lid_switch(true);
        assert!(state.lid_closed);
        assert_eq!(state.power.state(), PowerState::Blanked);
        assert!(!state.power.is_dpms_on());
        assert!(!state.outputs[0].dpms_on);

        // Opening the lid must call notify_user_activity() and wake DPMS immediately.
        state.handle_lid_switch(false);
        assert!(!state.lid_closed);
        assert_eq!(state.power.state(), PowerState::Active);
        assert!(state.power.is_dpms_on());
        assert!(state.outputs[0].dpms_on);

        // Also simulate delayed gpio-keys-polled Switch::Lid Off arriving after LockedAndBlanked resume.
        state.handle_power_event(PowerEvent::BeforeSleep);
        state.handle_power_event(PowerEvent::SessionLocked);
        state.handle_power_event(PowerEvent::Resume {
            spurious_wake: true,
        });
        assert_eq!(state.power.state(), PowerState::LockedAndBlanked);
        state.handle_lid_switch(true);
        assert!(!state.power.is_dpms_on());

        // Add an external output to verify layout recomputation re-enables eDP-1 and wakes DPMS on open.
        push_test_output(&mut state, "DP-1", false, 1920);
        state.recompute_output_layout();
        assert!(!state.outputs[0].enabled);
        assert!(state.outputs[1].enabled);

        state.handle_lid_switch(false);
        assert!(!state.lid_closed);
        assert!(state.outputs[0].enabled);
        assert!(state.outputs[1].enabled);
        assert_eq!(state.power.state(), PowerState::Locked);
        assert!(state.power.is_dpms_on());
        assert!(state.outputs[0].dpms_on);
        assert!(state.outputs[1].dpms_on);

        state.shutdown_services();
        Ok(())
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct TestSwitchDevice;

    impl smithay::backend::input::Device for TestSwitchDevice {
        fn id(&self) -> String {
            "test-lid".to_string()
        }
        fn name(&self) -> String {
            "Lid Switch".to_string()
        }
        fn has_capability(&self, _capability: smithay::backend::input::DeviceCapability) -> bool {
            false
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    struct TestSwitchEvent {
        switch: Option<Switch>,
        state: SwitchState,
    }

    struct TestSwitchBackend;

    impl smithay::backend::input::Event<TestSwitchBackend> for TestSwitchEvent {
        fn time(&self) -> InputTime {
            InputTime::from_millis(0)
        }
        fn device(&self) -> TestSwitchDevice {
            TestSwitchDevice
        }
    }

    impl SwitchToggleEvent<TestSwitchBackend> for TestSwitchEvent {
        fn switch(&self) -> Option<Switch> {
            self.switch
        }
        fn state(&self) -> SwitchState {
            self.state
        }
    }

    impl InputBackend for TestSwitchBackend {
        type Device = TestSwitchDevice;
        type KeyboardKeyEvent = smithay::backend::input::UnusedEvent;
        type PointerAxisEvent = smithay::backend::input::UnusedEvent;
        type PointerButtonEvent = smithay::backend::input::UnusedEvent;
        type PointerMotionEvent = smithay::backend::input::UnusedEvent;
        type PointerMotionAbsoluteEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeUpdateEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeEndEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchBeginEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchUpdateEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchEndEvent = smithay::backend::input::UnusedEvent;
        type GestureHoldBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureHoldEndEvent = smithay::backend::input::UnusedEvent;
        type TouchDownEvent = smithay::backend::input::UnusedEvent;
        type TouchUpEvent = smithay::backend::input::UnusedEvent;
        type TouchMotionEvent = smithay::backend::input::UnusedEvent;
        type TouchCancelEvent = smithay::backend::input::UnusedEvent;
        type TouchFrameEvent = smithay::backend::input::UnusedEvent;
        type TabletToolAxisEvent = smithay::backend::input::UnusedEvent;
        type TabletToolProximityEvent = smithay::backend::input::UnusedEvent;
        type TabletToolTipEvent = smithay::backend::input::UnusedEvent;
        type TabletToolButtonEvent = smithay::backend::input::UnusedEvent;
        type SwitchToggleEvent = TestSwitchEvent;
        type SpecialEvent = ();
    }

    #[test]
    fn process_input_switch_toggle_routes_lid_events_only() -> Result<(), String> {
        let mut state = init_test_state()?;
        push_test_output(&mut state, "eDP-1", true, 0);
        state.handle_power_event(PowerEvent::IdleBlankTimeout);
        assert!(!state.power.is_dpms_on());

        // Non-lid switches must neither toggle lid_closed nor wake DPMS.
        state.process_input_event::<TestSwitchBackend>(InputEvent::SwitchToggle {
            event: TestSwitchEvent {
                switch: Some(Switch::TabletMode),
                state: SwitchState::Off,
            },
        });
        assert!(!state.lid_closed);
        assert!(!state.power.is_dpms_on());

        // Switch::Lid On closes lid without waking display.
        state.process_input_event::<TestSwitchBackend>(InputEvent::SwitchToggle {
            event: TestSwitchEvent {
                switch: Some(Switch::Lid),
                state: SwitchState::On,
            },
        });
        assert!(state.lid_closed);
        assert!(!state.power.is_dpms_on());

        // Switch::Lid Off opens lid and wakes display via notify_user_activity().
        state.process_input_event::<TestSwitchBackend>(InputEvent::SwitchToggle {
            event: TestSwitchEvent {
                switch: Some(Switch::Lid),
                state: SwitchState::Off,
            },
        });
        assert!(!state.lid_closed);
        assert!(state.power.is_dpms_on());
        assert!(state.outputs[0].dpms_on);

        state.shutdown_services();
        Ok(())
    }
}
