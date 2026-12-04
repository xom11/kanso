use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::time::Duration;

use kanso_core::{OutputId, StackingManager, WindowId};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::{
    default_primary_scanout_output_compare, AsRenderElements, Kind, RenderElementStates,
};
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::backend::renderer::{Color32F, ImportAll, ImportMem, Renderer, Texture};
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::{
    send_frames_surface_tree, surface_presentation_feedback_flags_from_states,
    surface_primary_scanout_output, take_presentation_feedback_surface_tree,
    update_surface_primary_scanout_output, OutputPresentationFeedback,
};
use smithay::desktop::{layer_map_for_output, Space, Window};
use smithay::input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::render_elements;
use smithay::utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Transform};
use smithay::wayland::compositor::{
    with_states, with_surface_tree_upward, SurfaceAttributes, SurfaceData, TraversalAction,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

use super::state::{DndIcon, ManagedOutput, ManagedWindow};
use super::util::lock_or_recover;

pub const DEFAULT_CLEAR_COLOR: Color32F = Color32F::new(0.08, 0.09, 0.12, 1.0);
pub const LOCK_CLEAR_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// Cached rendered cursor buffer along with its physical hotspot and buffer scale.
#[derive(Debug, Clone)]
pub struct CachedCursor {
    pub buffer: MemoryRenderBuffer,
    pub hotspot: Point<i32, Physical>,
    pub scale: i32,
}

/// On-demand XCursor theme cache keyed by `(cursor_name, integer_scale)`.
#[derive(Debug)]
pub struct CursorCache {
    theme_name: String,
    base_size: u32,
    theme: xcursor::CursorTheme,
    entries: HashMap<(String, i32), CachedCursor>,
}

impl CursorCache {
    /// Initialize a cursor cache for `theme_name` and logical `base_size`.
    pub fn new(theme_name: impl Into<String>, base_size: u32) -> Self {
        let theme_name = theme_name.into();
        let base_size = base_size.max(1);
        let theme = xcursor::CursorTheme::load(&theme_name);
        Self {
            theme_name,
            base_size,
            theme,
            entries: HashMap::new(),
        }
    }

    /// Return the cached buffer for `icon` at `integer_scale`, automatically invalidating
    /// cached entries whenever `theme_name` or `base_size` changes.
    pub fn get_or_load(
        &mut self,
        icon: CursorIcon,
        integer_scale: i32,
        theme_name: &str,
        base_size: u32,
    ) -> &CachedCursor {
        let base_size = base_size.max(1);
        if self.theme_name != theme_name || self.base_size != base_size {
            self.theme_name = theme_name.to_string();
            self.base_size = base_size;
            self.theme = xcursor::CursorTheme::load(theme_name);
            self.entries.clear();
        }

        let target_scale = integer_scale.max(1);
        let key = (icon.name().to_string(), target_scale);
        match self.entries.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let loaded = load_cursor_for_icon(&self.theme, icon, base_size, target_scale);
                entry.insert(loaded)
            }
        }
    }
}

fn build_fallback_cursor_pixels() -> Vec<u8> {
    // Fallback 16x16 white/black arrow RGBA cursor when no XCursor theme is installed.
    let mut pixels = vec![0u8; 16 * 16 * 4];
    for y in 0..14usize {
        for x in 0..=y.min(10) {
            let idx = (y * 16 + x) * 4;
            let border = x == 0 || x == y.min(10) || y == 13;
            if border {
                pixels[idx..idx + 4].copy_from_slice(&[0x10, 0x10, 0x10, 0xff]);
            } else {
                pixels[idx..idx + 4].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
            }
        }
    }
    pixels
}

fn fallback_cached_cursor() -> CachedCursor {
    let pixels = build_fallback_cursor_pixels();
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        (16, 16),
        1,
        Transform::Normal,
        None,
    );
    CachedCursor {
        buffer,
        hotspot: Point::from((1, 1)),
        scale: 1,
    }
}

fn load_cursor_for_icon(
    theme: &xcursor::CursorTheme,
    icon: CursorIcon,
    base_size: u32,
    integer_scale: i32,
) -> CachedCursor {
    let integer_scale = integer_scale.max(1);
    let target_px = base_size.saturating_mul(integer_scale as u32);
    let candidates = std::iter::once(icon.name())
        .chain(icon.alt_names().iter().copied())
        .chain(["left_ptr", "default"]);

    for name in candidates {
        let Some(icon_path) = theme.load_icon(name) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(icon_path) else {
            continue;
        };
        let Some(images) = xcursor::parser::parse_xcursor(&bytes) else {
            continue;
        };
        let Some(best) = images
            .iter()
            .filter(|img| {
                img.width > 0
                    && img.height > 0
                    && usize::try_from(img.width)
                        .ok()
                        .and_then(|w| {
                            usize::try_from(img.height)
                                .ok()
                                .and_then(|h| w.checked_mul(h))
                        })
                        .and_then(|px| px.checked_mul(4))
                        .is_some_and(|need| img.pixels_rgba.len() >= need)
            })
            .min_by_key(|img| (target_px as i32 - img.size as i32).abs())
        else {
            continue;
        };

        let buf_scale = if best.size > 0 && base_size > 0 {
            ((f64::from(best.size) / f64::from(base_size)).round() as i32).clamp(1, integer_scale)
        } else {
            integer_scale
        };
        let buffer = MemoryRenderBuffer::from_slice(
            &best.pixels_rgba,
            Fourcc::Argb8888,
            (best.width as i32, best.height as i32),
            buf_scale,
            Transform::Normal,
            None,
        );
        return CachedCursor {
            buffer,
            hotspot: Point::from((best.xhot as i32, best.yhot as i32)),
            scale: buf_scale,
        };
    }

    fallback_cached_cursor()
}

render_elements! {
    pub KansoRenderElements<R> where R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
    Memory=MemoryRenderBufferRenderElement<R>,
}

impl<R> std::fmt::Debug for KansoRenderElements<R>
where
    R: Renderer,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(el) => f.debug_tuple("Surface").field(el).finish(),
            Self::Memory(el) => f.debug_tuple("Memory").field(el).finish(),
            Self::_GenericCatcher(el) => f.debug_tuple("_GenericCatcher").field(el).finish(),
        }
    }
}

/// Build cursor and DnD render elements using [`CursorCache`] for themed, HiDPI-scaled cursors.
#[allow(clippy::too_many_arguments)]
pub fn collect_pointer_and_dnd_elements_with_cache<R>(
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    integer_scale: i32,
    pointer_location: Point<f64, Logical>,
    cursor_status: &CursorImageStatus,
    cursor_cache: Option<&mut CursorCache>,
    cursor_theme: &str,
    cursor_size: u32,
    dnd_icon: Option<&DndIcon>,
    renderer: &mut R,
) -> Vec<KansoRenderElements<R>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let mut elements = Vec::new();
    if !output_geo.to_f64().contains(pointer_location) {
        return elements;
    }

    let rel_cursor = pointer_location - output_geo.loc.to_f64();

    match cursor_status {
        CursorImageStatus::Hidden => {}
        CursorImageStatus::Named(icon) => {
            if let Some(cache) = cursor_cache {
                let cached = cache.get_or_load(*icon, integer_scale, cursor_theme, cursor_size);
                let buf_scale = f64::from(cached.scale.max(1));
                let hotspot_logical = Point::<f64, Logical>::from((
                    f64::from(cached.hotspot.x) / buf_scale,
                    f64::from(cached.hotspot.y) / buf_scale,
                ));
                let pos = (rel_cursor - hotspot_logical)
                    .to_physical(scale)
                    .to_i32_round::<i32>()
                    .to_f64();
                if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    pos,
                    &cached.buffer,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                ) {
                    elements.push(KansoRenderElements::Memory(elem));
                }
            }
        }
        CursorImageStatus::Surface(surface) => {
            if surface.alive() {
                let hotspot = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<std::sync::Mutex<CursorImageAttributes>>()
                        .map(|m| lock_or_recover(m).hotspot)
                        .unwrap_or_default()
                });
                let pos = (rel_cursor - hotspot.to_f64())
                    .to_physical(scale)
                    .to_i32_round();
                let elems: Vec<KansoRenderElements<R>> = render_elements_from_surface_tree(
                    renderer,
                    surface,
                    pos,
                    scale,
                    1.0,
                    Kind::Cursor,
                );
                elements.extend(elems);
            }
        }
    }

    if let Some(icon) = dnd_icon {
        if icon.surface.alive() {
            let pos = (rel_cursor + icon.offset.to_f64())
                .to_physical(scale)
                .to_i32_round();
            let elems: Vec<KansoRenderElements<R>> = AsRenderElements::<R>::render_elements(
                &SurfaceTree::from_surface(&icon.surface),
                renderer,
                pos,
                scale,
                1.0,
            );
            elements.extend(elems);
        }
    }

    elements
}

/// Collect front-to-back render elements for `output`, honoring session lock,
/// layer-shell tiers, and [`StackingManager::render_order_for_output()`].
#[allow(clippy::too_many_arguments)]
pub fn collect_output_elements<R>(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    wm: &StackingManager,
    windows: &HashMap<WindowId, ManagedWindow>,
    output: &Output,
    renderer: &mut R,
    extra_top_elements: impl IntoIterator<Item = KansoRenderElements<R>>,
) -> (Vec<KansoRenderElements<R>>, Color32F)
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let scale = Scale::from(output.current_scale().fractional_scale());
    let mut elements: Vec<KansoRenderElements<R>> = extra_top_elements.into_iter().collect();

    if locked {
        if let Some(managed) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = managed.lock_surface {
                let lock_elems: Vec<KansoRenderElements<R>> = render_elements_from_surface_tree(
                    renderer,
                    lock_surface.wl_surface(),
                    Point::from((0, 0)),
                    scale,
                    1.0,
                    Kind::Unspecified,
                );
                elements.extend(lock_elems);
            }
        }
        return (elements, LOCK_CLEAR_COLOR);
    }

    let out_geo = space
        .output_geometry(output)
        .unwrap_or_else(|| Rectangle::from_size((1920, 1080).into()));
    let layers = layer_map_for_output(output);

    for kind in [WlrLayer::Overlay, WlrLayer::Top] {
        for layer in layers.layers_on(kind).rev() {
            let Some(layer_geo) = layers.layer_geometry(layer) else {
                continue;
            };
            let pos = layer_geo.loc.to_f64().to_physical(scale).to_i32_round();
            let layer_elems: Vec<KansoRenderElements<R>> =
                AsRenderElements::<R>::render_elements(layer, renderer, pos, scale, 1.0);
            elements.extend(layer_elems);
        }
    }

    let out_id = OutputId::new(output.name());
    for id in wm.render_order_for_output(&out_id).into_iter().rev() {
        let Some(win) = windows.get(&id) else {
            continue;
        };
        let win_loc: Point<f64, Logical> = wm
            .window(id)
            .map(|w| (w.rect.x, w.rect.y).into())
            .unwrap_or_else(|| {
                space
                    .element_location(&win.window)
                    .unwrap_or(out_geo.loc)
                    .to_f64()
            });
        let geo_loc = win.window.geometry().loc.to_f64();
        let rel_loc: Point<i32, Physical> = (win_loc - geo_loc - out_geo.loc.to_f64())
            .to_physical(scale)
            .to_i32_round();
        let win_elems: Vec<KansoRenderElements<R>> =
            AsRenderElements::<R>::render_elements(&win.window, renderer, rel_loc, scale, 1.0);
        elements.extend(win_elems);
    }

    for kind in [WlrLayer::Bottom, WlrLayer::Background] {
        for layer in layers.layers_on(kind).rev() {
            let Some(layer_geo) = layers.layer_geometry(layer) else {
                continue;
            };
            let pos = layer_geo.loc.to_f64().to_physical(scale).to_i32_round();
            let layer_elems: Vec<KansoRenderElements<R>> =
                AsRenderElements::<R>::render_elements(layer, renderer, pos, scale, 1.0);
            elements.extend(layer_elems);
        }
    }

    (elements, DEFAULT_CLEAR_COLOR)
}

fn update_surface_scanout_and_scale(
    surface: &WlSurface,
    surf_states: &SurfaceData,
    output: &Output,
    states: &RenderElementStates,
) {
    let primary = update_surface_primary_scanout_output(
        surface,
        output,
        surf_states,
        None,
        states,
        default_primary_scanout_output_compare,
    );
    if let Some(ref out) = primary {
        with_fractional_scale(surf_states, |fs| {
            fs.set_preferred_scale(out.current_scale().fractional_scale());
        });
    }
}

fn surface_has_eligible_frame_callbacks(
    surface: &WlSurface,
    states: &SurfaceData,
    output: &Output,
) -> bool {
    let has_buffer = states
        .data_map
        .get::<RendererSurfaceStateUserData>()
        .is_some_and(|d| lock_or_recover(d).buffer().is_some());
    if !has_buffer {
        return false;
    }
    let has_callbacks = !states
        .cached_state
        .get::<SurfaceAttributes>()
        .current()
        .frame_callbacks
        .is_empty();
    if !has_callbacks {
        return false;
    }
    surface_primary_scanout_output(surface, states).is_none_or(|out| out == *output)
}

/// Check whether any visible mapped surface on `output` currently has eligible pending `wl_surface.frame` callbacks.
pub fn has_eligible_frame_callbacks(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
) -> bool {
    let found = std::cell::Cell::new(false);
    if locked {
        if let Some(mo) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = mo.lock_surface {
                with_surface_tree_upward(
                    lock_surface.wl_surface(),
                    (),
                    |_, states, _| {
                        let mapped = states
                            .data_map
                            .get::<RendererSurfaceStateUserData>()
                            .is_some_and(|d| lock_or_recover(d).buffer().is_some());
                        if mapped {
                            TraversalAction::DoChildren(())
                        } else {
                            TraversalAction::SkipChildren
                        }
                    },
                    |surface, states, _| {
                        if !found.get()
                            && surface_has_eligible_frame_callbacks(surface, states, output)
                        {
                            found.set(true);
                        }
                    },
                    |_, _, _| !found.get(),
                );
            }
        }
        return found.get();
    }

    for window in space.elements() {
        if space.outputs_for_element(window).contains(output) {
            window.with_surfaces(|surface, surf_states| {
                if !found.get()
                    && surface_has_eligible_frame_callbacks(surface, surf_states, output)
                {
                    found.set(true);
                }
            });
            if found.get() {
                return true;
            }
        }
    }

    let map = layer_map_for_output(output);
    for layer in map.layers() {
        layer.with_surfaces(|surface, surf_states| {
            if !found.get() && surface_has_eligible_frame_callbacks(surface, surf_states, output) {
                found.set(true);
            }
        });
        if found.get() {
            return true;
        }
    }
    false
}

fn send_frame_callbacks_output_with<F>(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
    time: Duration,
    throttle: Option<Duration>,
    primary_scan_out_output: F,
) where
    F: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy,
{
    if locked {
        if let Some(mo) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = mo.lock_surface {
                send_frames_surface_tree(
                    lock_surface.wl_surface(),
                    output,
                    time,
                    throttle,
                    primary_scan_out_output,
                );
            }
        }
        return;
    }

    for window in space.elements() {
        if space.outputs_for_element(window).contains(output) {
            window.send_frame(output, time, throttle, primary_scan_out_output);
        }
    }

    let map = layer_map_for_output(output);
    for layer in map.layers() {
        layer.send_frame(output, time, throttle, primary_scan_out_output);
    }
}

/// Send pending `wl_surface.frame` callbacks on `output` without mutating scanout output state.
pub fn send_pending_frame_callbacks_output(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
    time: Duration,
) {
    send_frame_callbacks_output_with(
        locked,
        outputs,
        space,
        output,
        time,
        Some(Duration::from_secs(1)),
        surface_primary_scanout_output,
    );
}

/// Send pending `wl_surface.frame` callbacks on a headless `output` without scanout throttling.
pub fn send_headless_frame_callbacks_output(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
    time: Duration,
) {
    send_frame_callbacks_output_with(locked, outputs, space, output, time, None, |_, _| {
        Some(output.clone())
    });
}

/// Update primary scanout outputs and send `wl_surface.frame` callbacks on `output`.
pub fn post_repaint_output(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
    time: Duration,
    states: &RenderElementStates,
) {
    if locked {
        if let Some(mo) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = mo.lock_surface {
                let root = lock_surface.wl_surface();
                with_surface_tree_upward(
                    root,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |surface, surf_states, _| {
                        update_surface_scanout_and_scale(surface, surf_states, output, states);
                    },
                    |_, _, _| true,
                );
            }
        }
    } else {
        for window in space.elements() {
            window.with_surfaces(|surface, surf_states| {
                update_surface_scanout_and_scale(surface, surf_states, output, states);
            });
        }

        let map = layer_map_for_output(output);
        for layer in map.layers() {
            layer.with_surfaces(|surface, surf_states| {
                update_surface_scanout_and_scale(surface, surf_states, output, states);
            });
        }
    }

    send_pending_frame_callbacks_output(locked, outputs, space, output, time);
}

/// Collect presentation feedback objects for surfaces rendered on `output`.
pub fn take_output_presentation_feedback(
    locked: bool,
    outputs: &[ManagedOutput],
    output: &Output,
    space: &Space<Window>,
    render_element_states: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut feedback = OutputPresentationFeedback::new(output);
    if locked {
        if let Some(mo) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = mo.lock_surface {
                take_presentation_feedback_surface_tree(
                    lock_surface.wl_surface(),
                    &mut feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            }
        }
        return feedback;
    }

    for window in space.elements() {
        if space.outputs_for_element(window).contains(output) {
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(
                        surface,
                        None,
                        render_element_states,
                    )
                },
            );
        }
    }
    let map = layer_map_for_output(output);
    for layer in map.layers() {
        layer.take_presentation_feedback(
            &mut feedback,
            surface_primary_scanout_output,
            |surface, _| {
                surface_presentation_feedback_flags_from_states(
                    surface,
                    None,
                    render_element_states,
                )
            },
        );
    }
    feedback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_cache_invalidation_and_fallback() {
        let mut cache = CursorCache::new("kanso-nonexistent-theme-a", 24);
        {
            let first = cache.get_or_load(CursorIcon::Default, 2, "kanso-nonexistent-theme-a", 24);
            assert_eq!(first.hotspot, Point::from((1, 1)));
            assert_eq!(first.scale, 1);
        }
        assert_eq!(cache.entries.len(), 1);

        let _ = cache.get_or_load(CursorIcon::Pointer, 2, "kanso-nonexistent-theme-a", 24);
        assert_eq!(cache.entries.len(), 2);

        // Changing base size clears prior entries.
        let _ = cache.get_or_load(CursorIcon::Default, 2, "kanso-nonexistent-theme-a", 32);
        assert_eq!(cache.entries.len(), 1);

        // Changing theme clears prior entries.
        let _ = cache.get_or_load(CursorIcon::Default, 1, "kanso-nonexistent-theme-b", 32);
        assert_eq!(cache.entries.len(), 1);
    }
}
