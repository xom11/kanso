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
use smithay::backend::renderer::{Color32F, ImportAll, ImportMem, Renderer, Texture};
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::{
    send_frames_surface_tree, surface_presentation_feedback_flags_from_states,
    surface_primary_scanout_output, update_surface_primary_scanout_output,
    OutputPresentationFeedback,
};
use smithay::desktop::{layer_map_for_output, Space, Window};
use smithay::input::pointer::{CursorImageAttributes, CursorImageStatus};
use smithay::output::Output;
use smithay::render_elements;
use smithay::utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Transform};
use smithay::wayland::compositor::with_states;
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

use super::state::{DndIcon, ManagedOutput, ManagedWindow};
use super::util::lock_or_recover;

pub const DEFAULT_CLEAR_COLOR: Color32F = Color32F::new(0.08, 0.09, 0.12, 1.0);
pub const LOCK_CLEAR_COLOR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// Load the configured XCursor theme's default arrow cursor, falling back to a 16x16 RGBA arrow.
pub fn load_fallback_cursor_buffer(theme_name: &str, size: u32) -> MemoryRenderBuffer {
    let theme = xcursor::CursorTheme::load(theme_name);
    if let Some(icon_path) = theme.load_icon("default") {
        if let Ok(bytes) = std::fs::read(icon_path) {
            if let Some(images) = xcursor::parser::parse_xcursor(&bytes) {
                if let Some(best) = images
                    .iter()
                    .min_by_key(|img| (size as i32 - img.size as i32).abs())
                {
                    return MemoryRenderBuffer::from_slice(
                        &best.pixels_rgba,
                        Fourcc::Argb8888,
                        (best.width as i32, best.height as i32),
                        1,
                        Transform::Normal,
                        None,
                    );
                }
            }
        }
    }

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
    MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        (16, 16),
        1,
        Transform::Normal,
        None,
    )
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

/// Build cursor and DnD render elements positioned relative to `output`.
pub fn collect_pointer_and_dnd_elements<R>(
    output_geo: Rectangle<i32, Logical>,
    scale: Scale<f64>,
    pointer_location: Point<f64, Logical>,
    cursor_status: &CursorImageStatus,
    software_cursor: Option<&MemoryRenderBuffer>,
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
        CursorImageStatus::Named(_) => {
            if let Some(buffer) = software_cursor {
                let pos = rel_cursor.to_physical(scale);
                if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    pos,
                    buffer,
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
        let win_loc = space.element_location(&win.window).unwrap_or(out_geo.loc);
        let rel_loc: Point<i32, Physical> = (win_loc - out_geo.loc)
            .to_f64()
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

/// Update primary scanout outputs and send `wl_surface.frame` callbacks on `output`.
pub fn post_repaint_output(
    locked: bool,
    outputs: &[ManagedOutput],
    space: &Space<Window>,
    output: &Output,
    time: Duration,
    states: &RenderElementStates,
) {
    let throttle = Some(Duration::from_secs(1));

    if locked {
        if let Some(mo) = outputs.iter().find(|o| &o.output == output) {
            if let Some(ref lock_surface) = mo.lock_surface {
                send_frames_surface_tree(
                    lock_surface.wl_surface(),
                    output,
                    time,
                    throttle,
                    surface_primary_scanout_output,
                );
            }
        }
        return;
    }

    for window in space.elements() {
        window.with_surfaces(|surface, surf_states| {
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
        });
        if space.outputs_for_element(window).contains(output) {
            window.send_frame(output, time, throttle, surface_primary_scanout_output);
        }
    }

    let map = layer_map_for_output(output);
    for layer in map.layers() {
        layer.with_surfaces(|surface, surf_states| {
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
        });
        layer.send_frame(output, time, throttle, surface_primary_scanout_output);
    }
}

/// Collect presentation feedback objects for surfaces rendered on `output`.
pub fn take_output_presentation_feedback(
    output: &Output,
    space: &Space<Window>,
    render_element_states: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut feedback = OutputPresentationFeedback::new(output);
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
