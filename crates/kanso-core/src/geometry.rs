use std::fmt;

use serde::{Deserialize, Serialize};

/// Opaque unique identifier for a managed window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WindowId(pub u64);

/// Identifier for a physical or virtual display output (e.g., `"eDP-1"`, `"DP-2"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OutputId(pub String);

impl OutputId {
    /// Creates a new [`OutputId`] from any string-like value.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the underlying output name slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for OutputId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for OutputId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for OutputId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One-based workspace identifier (`1..=N`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkspaceId(pub u8);

impl WorkspaceId {
    /// Constructs a [`WorkspaceId`] if `id >= 1`, returning `None` for `0`.
    pub const fn new(id: u8) -> Option<Self> {
        if id == 0 {
            None
        } else {
            Some(Self(id))
        }
    }

    /// Returns the raw 1-based workspace number.
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// 2D point in logical compositor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LogicalPoint {
    /// Horizontal offset in logical pixels.
    pub x: f64,
    /// Vertical offset in logical pixels.
    pub y: f64,
}

impl LogicalPoint {
    /// Creates a new [`LogicalPoint`].
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Axis-aligned rectangle in logical compositor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LogicalRect {
    /// Left X coordinate in logical pixels.
    pub x: f64,
    /// Top Y coordinate in logical pixels.
    pub y: f64,
    /// Width in logical pixels.
    pub width: f64,
    /// Height in logical pixels.
    pub height: f64,
}

impl LogicalRect {
    /// Creates a new [`LogicalRect`].
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns the right edge (`x + width`).
    pub fn right(self) -> f64 {
        self.x + self.width
    }

    /// Returns the bottom edge (`y + height`).
    pub fn bottom(self) -> f64 {
        self.y + self.height
    }

    /// Returns the top-left origin point.
    pub const fn origin(self) -> LogicalPoint {
        LogicalPoint::new(self.x, self.y)
    }

    /// Returns `true` if the rectangle has non-positive or non-finite extent.
    pub fn is_empty(self) -> bool {
        !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
            || self.width <= 0.0
            || self.height <= 0.0
    }

    /// Returns `true` if `point` lies inside `[x, right) x [y, bottom)`.
    pub fn contains_point(self, point: LogicalPoint) -> bool {
        if self.is_empty() || !point.x.is_finite() || !point.y.is_finite() {
            return false;
        }
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
    }

    /// Clamps `self` so it fits within `bounds` while preserving size up to `bounds`'s extent.
    pub fn clamp_into(self, bounds: LogicalRect) -> LogicalRect {
        let sanitized = sanitize_rect(self);
        if bounds.is_empty() {
            return sanitized;
        }
        let w = sanitized.width.clamp(0.0, bounds.width);
        let h = sanitized.height.clamp(0.0, bounds.height);
        let max_x = (bounds.right() - w).max(bounds.x);
        let max_y = (bounds.bottom() - h).max(bounds.y);
        let x = sanitized.x.clamp(bounds.x, max_x);
        let y = sanitized.y.clamp(bounds.y, max_y);
        LogicalRect::new(x, y, w, h)
    }
}

/// Axis-aligned rectangle in integer physical output pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PhysicalRect {
    /// Left X coordinate in physical pixels.
    pub x: i32,
    /// Top Y coordinate in physical pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: i32,
    /// Height in physical pixels.
    pub height: i32,
}

impl PhysicalRect {
    /// Creates a new [`PhysicalRect`].
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Returns the right edge (`x.saturating_add(width)`).
    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }

    /// Returns the bottom edge (`y.saturating_add(height)`).
    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    /// Returns `true` if `width <= 0 || height <= 0`.
    pub const fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }
}

/// Screen edge for half-screen window snapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// Left half of the workarea.
    Left,
    /// Right half of the workarea.
    Right,
    /// Top half of the workarea.
    Up,
    /// Bottom half of the workarea.
    Down,
}

/// Target region for instant window snapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapTarget {
    /// Snap to a half along the specified edge.
    Half(Edge),
    /// Snap to the top-left quarter.
    QuarterTopLeft,
    /// Snap to the top-right quarter.
    QuarterTopRight,
    /// Snap to the bottom-left quarter.
    QuarterBottomLeft,
    /// Snap to the bottom-right quarter.
    QuarterBottomRight,
}

/// Window decoration negotiation preference (`xdg-decoration`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecorationMode {
    /// Client-side decorations (default for Kanso).
    #[default]
    Client,
    /// Server-side decorations.
    Server,
}

#[inline]
pub(crate) fn sanitize_finite(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

#[inline]
pub(crate) fn sanitize_rect(rect: LogicalRect) -> LogicalRect {
    LogicalRect {
        x: sanitize_finite(rect.x),
        y: sanitize_finite(rect.y),
        width: sanitize_finite(rect.width).max(0.0),
        height: sanitize_finite(rect.height).max(0.0),
    }
}

#[inline]
fn sanitize_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

#[inline]
fn round_edge(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    value.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// Rounds a [`LogicalRect`] into physical pixels by rounding both start and end
/// coordinates (`x`, `y`, `x + width`, `y + height`).
///
/// Rounding endpoints rather than rounding origin and size independently guarantees
/// that adjacent snapped rectangles sharing a logical boundary also share the exact
/// same physical boundary pixel, eliminating 1px gaps and overlaps at fractional scales
/// such as `1.25` or `2.0`.
pub fn round_rect_to_physical(rect: LogicalRect, scale: f64) -> PhysicalRect {
    let s = sanitize_scale(scale);
    let r = sanitize_rect(rect);
    let x1 = round_edge(r.x * s);
    let y1 = round_edge(r.y * s);
    let x2 = round_edge((r.x + r.width) * s);
    let y2 = round_edge((r.y + r.height) * s);
    PhysicalRect {
        x: x1,
        y: y1,
        width: x2.saturating_sub(x1).max(0),
        height: y2.saturating_sub(y1).max(0),
    }
}

/// Aligns a [`LogicalRect`] to the physical pixel grid at `scale` and converts
/// the quantized physical coordinates back to logical coordinates.
pub fn snap_logical_to_pixel_grid(rect: LogicalRect, scale: f64) -> LogicalRect {
    let s = sanitize_scale(scale);
    let phys = round_rect_to_physical(rect, s);
    LogicalRect {
        x: phys.x as f64 / s,
        y: phys.y as f64 / s,
        width: phys.width as f64 / s,
        height: phys.height as f64 / s,
    }
}

/// Converts a logical rectangle into integer Wayland position and configure size `(x, y, width, height)`
/// by snapping endpoints on the physical pixel grid first so adjacent rectangles share exact boundaries
/// across fractional scales such as `1.25`.
pub fn pixel_grid_configure_rect(rect: LogicalRect, scale: f64) -> (i32, i32, i32, i32) {
    let s = sanitize_scale(scale);
    let phys = round_rect_to_physical(rect, s);
    let x1 = round_edge(phys.x as f64 / s);
    let y1 = round_edge(phys.y as f64 / s);
    let x2 = round_edge((phys.x + phys.width) as f64 / s);
    let y2 = round_edge((phys.y + phys.height) as f64 / s);
    (x1, y1, (x2 - x1).max(1), (y2 - y1).max(1))
}

/// Computes the logical geometry for a [`SnapTarget`] within `workarea` using `gap`.
pub fn compute_snap_rect(target: SnapTarget, workarea: LogicalRect, gap: i32) -> LogicalRect {
    let w = sanitize_rect(workarea);
    let g = gap.max(0) as f64;
    let ix = w.x + g;
    let iy = w.y + g;
    let iw = (w.width - 2.0 * g).max(0.0);
    let ih = (w.height - 2.0 * g).max(0.0);

    let half_w = (iw - g).max(0.0) * 0.5;
    let right_x = ix + half_w + g;
    let right_w = ((ix + iw) - right_x).max(0.0);

    let half_h = (ih - g).max(0.0) * 0.5;
    let bottom_y = iy + half_h + g;
    let bottom_h = ((iy + ih) - bottom_y).max(0.0);

    match target {
        SnapTarget::Half(Edge::Left) => LogicalRect::new(ix, iy, half_w, ih),
        SnapTarget::Half(Edge::Right) => LogicalRect::new(right_x, iy, right_w, ih),
        SnapTarget::Half(Edge::Up) => LogicalRect::new(ix, iy, iw, half_h),
        SnapTarget::Half(Edge::Down) => LogicalRect::new(ix, bottom_y, iw, bottom_h),
        SnapTarget::QuarterTopLeft => LogicalRect::new(ix, iy, half_w, half_h),
        SnapTarget::QuarterTopRight => LogicalRect::new(right_x, iy, right_w, half_h),
        SnapTarget::QuarterBottomLeft => LogicalRect::new(ix, bottom_y, half_w, bottom_h),
        SnapTarget::QuarterBottomRight => LogicalRect::new(right_x, bottom_y, right_w, bottom_h),
    }
}

/// Computes a pixel-grid-aligned [`SnapTarget`] rectangle for a specific output `scale`.
pub fn compute_snap_rect_scaled(
    target: SnapTarget,
    workarea: LogicalRect,
    gap: i32,
    scale: f64,
) -> LogicalRect {
    snap_logical_to_pixel_grid(compute_snap_rect(target, workarea, gap), scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_id_rejects_zero_and_accepts_positive() {
        assert_eq!(WorkspaceId::new(0), None);
        assert_eq!(WorkspaceId::new(1).map(WorkspaceId::get), Some(1));
        assert_eq!(WorkspaceId::new(255).map(WorkspaceId::get), Some(255));
    }

    #[test]
    fn fractional_rounding_halves_at_1_25_and_2_0_have_zero_gap_or_overlap() {
        // Test across multiple logical widths including odd values that produce .5 / .25 / .75
        // physical pixels when multiplied by 1.25.
        let workareas = [
            LogicalRect::new(0.0, 0.0, 1536.0, 864.0), // 1920x1080 @ 1.25
            LogicalRect::new(0.0, 0.0, 1537.0, 865.0), // odd logical dimensions
            LogicalRect::new(1920.0, 0.0, 1535.0, 863.0), // non-zero offset + odd width/height
            LogicalRect::new(0.0, 0.0, 1920.0, 1080.0), // 3840x2160 @ 2.0
            LogicalRect::new(0.0, 0.0, 1919.0, 1079.0), // odd dimensions @ 2.0
        ];

        for scale in [1.25, 2.0] {
            for wa in workareas {
                let left = compute_snap_rect_scaled(SnapTarget::Half(Edge::Left), wa, 0, scale);
                let right = compute_snap_rect_scaled(SnapTarget::Half(Edge::Right), wa, 0, scale);
                let left_p = round_rect_to_physical(left, scale);
                let right_p = round_rect_to_physical(right, scale);
                let full_p = round_rect_to_physical(wa, scale);

                assert_eq!(left_p.x, full_p.x);
                assert_eq!(
                    left_p.right(),
                    right_p.x,
                    "horizontal seam mismatch at scale {scale} for {wa:?}: left={left_p:?}, right={right_p:?}"
                );
                assert_eq!(right_p.right(), full_p.right());
                assert_eq!(left_p.width + right_p.width, full_p.width);

                let top = compute_snap_rect_scaled(SnapTarget::Half(Edge::Up), wa, 0, scale);
                let bottom = compute_snap_rect_scaled(SnapTarget::Half(Edge::Down), wa, 0, scale);
                let top_p = round_rect_to_physical(top, scale);
                let bottom_p = round_rect_to_physical(bottom, scale);

                assert_eq!(top_p.y, full_p.y);
                assert_eq!(
                    top_p.bottom(),
                    bottom_p.y,
                    "vertical seam mismatch at scale {scale} for {wa:?}: top={top_p:?}, bottom={bottom_p:?}"
                );
                assert_eq!(bottom_p.bottom(), full_p.bottom());
                assert_eq!(top_p.height + bottom_p.height, full_p.height);
            }
        }
    }

    #[test]
    fn fractional_rounding_quarters_tile_exactly_at_1_25_and_2_0() {
        let wa = LogicalRect::new(0.0, 32.0, 1537.0, 833.0);
        for scale in [1.25, 2.0] {
            let tl = round_rect_to_physical(
                compute_snap_rect_scaled(SnapTarget::QuarterTopLeft, wa, 0, scale),
                scale,
            );
            let tr = round_rect_to_physical(
                compute_snap_rect_scaled(SnapTarget::QuarterTopRight, wa, 0, scale),
                scale,
            );
            let bl = round_rect_to_physical(
                compute_snap_rect_scaled(SnapTarget::QuarterBottomLeft, wa, 0, scale),
                scale,
            );
            let br = round_rect_to_physical(
                compute_snap_rect_scaled(SnapTarget::QuarterBottomRight, wa, 0, scale),
                scale,
            );
            let full = round_rect_to_physical(wa, scale);

            assert_eq!(tl.right(), tr.x);
            assert_eq!(bl.right(), br.x);
            assert_eq!(tl.bottom(), bl.y);
            assert_eq!(tr.bottom(), br.y);
            assert_eq!(tl.x, full.x);
            assert_eq!(tr.right(), full.right());
            assert_eq!(tl.y, full.y);
            assert_eq!(bl.bottom(), full.bottom());
            let total_area = (tl.width * tl.height)
                + (tr.width * tr.height)
                + (bl.width * bl.height)
                + (br.width * br.height);
            assert_eq!(total_area, full.width * full.height);
        }
    }

    #[test]
    fn snap_logical_to_pixel_grid_is_idempotent() {
        let raw = LogicalRect::new(10.3, 21.7, 768.5, 432.1);
        for scale in [1.25, 2.0] {
            let snapped_once = snap_logical_to_pixel_grid(raw, scale);
            let snapped_twice = snap_logical_to_pixel_grid(snapped_once, scale);
            assert_eq!(
                round_rect_to_physical(snapped_once, scale),
                round_rect_to_physical(snapped_twice, scale)
            );
        }
    }

    #[test]
    fn round_rect_handles_degenerate_scale_and_negative_size() {
        let rect = LogicalRect::new(10.0, 20.0, -50.0, f64::NAN);
        assert_eq!(
            round_rect_to_physical(rect, 0.0),
            PhysicalRect::new(10, 20, 0, 0)
        );
        assert_eq!(
            round_rect_to_physical(rect, -2.0),
            PhysicalRect::new(10, 20, 0, 0)
        );
        assert_eq!(
            round_rect_to_physical(rect, f64::NAN),
            PhysicalRect::new(10, 20, 0, 0)
        );
    }

    #[test]
    fn clamp_into_keeps_window_inside_bounds() {
        let bounds = LogicalRect::new(100.0, 50.0, 800.0, 600.0);
        let oversized = LogicalRect::new(20.0, 10.0, 1200.0, 900.0);
        assert_eq!(oversized.clamp_into(bounds), bounds);

        let off_bottom_right = LogicalRect::new(850.0, 620.0, 200.0, 150.0);
        assert_eq!(
            off_bottom_right.clamp_into(bounds),
            LogicalRect::new(700.0, 500.0, 200.0, 150.0)
        );
    }

    #[test]
    fn compute_snap_rect_respects_positive_gap() {
        let wa = LogicalRect::new(0.0, 0.0, 1000.0, 800.0);
        let left = compute_snap_rect(SnapTarget::Half(Edge::Left), wa, 10);
        let right = compute_snap_rect(SnapTarget::Half(Edge::Right), wa, 10);
        assert_eq!(left, LogicalRect::new(10.0, 10.0, 485.0, 780.0));
        assert_eq!(right, LogicalRect::new(505.0, 10.0, 485.0, 780.0));
        assert_eq!(right.x - left.right(), 10.0);
    }

    #[test]
    fn logical_rect_contains_point_and_empty_checks() {
        let r = LogicalRect::new(10.0, 20.0, 100.0, 50.0);
        assert!(!r.is_empty());
        assert!(r.contains_point(LogicalPoint::new(10.0, 20.0)));
        assert!(r.contains_point(LogicalPoint::new(109.9, 69.9)));
        assert!(!r.contains_point(LogicalPoint::new(110.0, 20.0)));
        assert!(!r.contains_point(LogicalPoint::new(10.0, 70.0)));
        assert!(!r.contains_point(LogicalPoint::new(f64::NAN, 25.0)));

        let empty = LogicalRect::new(0.0, 0.0, 0.0, 10.0);
        assert!(empty.is_empty());
        assert!(!empty.contains_point(LogicalPoint::new(0.0, 0.0)));
    }

    #[test]
    fn physical_rect_edges_and_empty_work_without_overflow() {
        let r = PhysicalRect::new(10, 20, 100, 200);
        assert_eq!(r.right(), 110);
        assert_eq!(r.bottom(), 220);
        assert!(!r.is_empty());

        let max_r = PhysicalRect::new(i32::MAX - 5, 0, 100, 10);
        assert_eq!(max_r.right(), i32::MAX);
        assert!(PhysicalRect::new(0, 0, 0, 10).is_empty());
        assert!(PhysicalRect::new(0, 0, 10, -1).is_empty());
    }

    #[test]
    fn pixel_grid_configure_rect_shares_boundaries_at_fractional_scales() {
        let wa = LogicalRect::new(0.0, 0.0, 1536.0, 864.0);
        for gap in [0, 4, 8] {
            let left = compute_snap_rect_scaled(SnapTarget::Half(Edge::Left), wa, gap, 1.25);
            let right = compute_snap_rect_scaled(SnapTarget::Half(Edge::Right), wa, gap, 1.25);
            let (lx, ly, lw, lh) = pixel_grid_configure_rect(left, 1.25);
            let (rx, ry, rw, rh) = pixel_grid_configure_rect(right, 1.25);
            assert_eq!(ly, ry);
            assert_eq!(lh, rh);
            assert!(lx >= 0 && lw >= 1 && rw >= 1);
            assert_eq!(rx - (lx + lw), gap);
            assert_eq!(rx + rw + gap, 1536);
        }

        // Exact edge sharing across odd logical widths at 1.25x.
        let left_odd = LogicalRect::new(0.0, 0.0, 771.2, 864.0);
        let right_odd = LogicalRect::new(771.2, 0.0, 764.8, 864.0);
        let (lx, _, lw, _) = pixel_grid_configure_rect(left_odd, 1.25);
        let (rx, _, rw, _) = pixel_grid_configure_rect(right_odd, 1.25);
        assert_eq!(lx + lw, rx);
        assert_eq!(rx + rw, 1536);
    }
}
