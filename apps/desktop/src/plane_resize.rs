#![forbid(unsafe_code)]
//! Corner-handle resizing of displayed plane cards (default datum planes and user planes).
//!
//! Display only: a drag previews locally and sends ONE request on release
//! (`SetDatumDisplay` / `SetPlaneDisplayBounds`, one undo step, no rebuild). Cards are UV
//! bounds, not centred on the frame origin: dragging a corner moves only that corner, the
//! opposite corner stays fixed (Shift keeps the aspect ratio). Ctrl resizes symmetrically
//! about the card's own centre.

use inventia_math::{DVec2, PlaneFrame3, Vec2};
use inventia_protocol::datum::{
    DEFAULT_PLANE_BOUNDS_MM, apply_datum_plane_bounds, centered_plane_bounds, clamp_plane_size, datum_plane_bounds,
    drag_plane_bounds, plane_bounds_center, plane_bounds_size,
};
use inventia_protocol::{ClientRequest, DatumDisplay, DatumKind, FeatureId, FeatureNode, PlaneData};
use inventia_render::{OrbitCamera, plane_card_corners_uv};

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;

/// Corner pick radius and drawn handle half-size (physical px).
pub const CORNER_PICK_RADIUS_PX: f32 = 9.0;
pub const HANDLE_HALF_PX: f32 = 4.0;
/// `|ray . normal|` below this = plane seen edge-on: no handles.
const EDGE_ON_COS: f64 = 0.08;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PlaneTarget {
    Datum(DatumKind),
    User(FeatureId),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CornerHit {
    pub target: PlaneTarget,
    /// Corner index in `plane_card_corners_uv` order.
    pub corner: usize,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PlaneResizeDrag {
    pub hit: CornerHit,
    pub frame: PlaneFrame3,
    /// Card bounds `[u_min, v_min, u_max, v_max]` at press / now.
    pub start_bounds_mm: [f64; 4],
    pub bounds_mm: [f64; 4],
}

#[derive(Clone, Debug, Default)]
pub struct PlaneResizeState {
    /// Corner under the cursor (handle highlighted, resize cursor).
    pub hover: Option<CornerHit>,
    pub drag: Option<PlaneResizeDrag>,
    /// Bounds sent on release, drawn until a newer snapshot arrives (no snap-back).
    pub pending: Option<(PlaneTarget, [f64; 4], u64)>,
}

impl PlaneResizeState {
    /// Bounds override currently shown for `target` (live drag or pending commit).
    pub fn override_for(&self, target: PlaneTarget) -> Option<[f64; 4]> {
        if let Some(d) = &self.drag
            && d.hit.target == target
        {
            return Some(d.bounds_mm);
        }
        self.pending.filter(|p| p.0 == target).map(|p| p.1)
    }

    /// A snapshot newer than the commit arrived: the server value is authoritative again.
    pub fn on_snapshot(&mut self, epoch: u64) {
        if self.pending.is_some_and(|p| epoch > p.2) {
            self.pending = None;
        }
    }
}

/// Unit signs `(su, sv)` of corner `i` (`[-u-v, +u-v, +u+v, -u+v]`).
pub fn corner_sign(corner: usize) -> (f64, f64) {
    match corner % 4 {
        0 => (-1.0, -1.0),
        1 => (1.0, -1.0),
        2 => (1.0, 1.0),
        _ => (-1.0, 1.0),
    }
}

/// Nearest projected corner within `radius_px` of `cursor_px`.
pub fn nearest_corner(corners_px: &[Option<Vec2>; 4], cursor_px: Vec2, radius_px: f32) -> Option<usize> {
    corners_px
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.map(|c| (i, (c - cursor_px).length())))
        .filter(|&(_, d)| d <= radius_px)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// New card bounds when `corner` is dragged to `cursor_uv` (plane-local mm): only that corner
/// moves, the opposite corner stays fixed. Per-axis by default; `uniform` keeps the start
/// aspect ratio. A corner dragged past the opposite one collapses to the minimum size.
pub fn drag_from_corner(start_bounds_mm: [f64; 4], corner: usize, cursor_uv: DVec2, uniform: bool) -> [f64; 4] {
    let (su, sv) = corner_sign(corner);
    drag_plane_bounds(start_bounds_mm, [su as i8, sv as i8], cursor_uv.to_array(), uniform)
}

/// Symmetric resize (Ctrl): new card size when `corner` is dragged to `cursor_uv`, measured
/// from the card's own centre, which stays fixed. Per-axis by default; `uniform` keeps the
/// start aspect ratio. A corner dragged past the centre collapses to the minimum size.
pub fn resize_from_corner(start_size_mm: [f64; 2], corner: usize, cursor_uv: DVec2, uniform: bool) -> [f64; 2] {
    let (su, sv) = corner_sign(corner);
    let (u, v) = (cursor_uv.x * su, cursor_uv.y * sv);
    let raw = if uniform {
        let c = DVec2::new(start_size_mm[0] * 0.5, start_size_mm[1] * 0.5);
        let k = (DVec2::new(u, v).dot(c) / c.length_squared().max(1e-12)).max(0.0);
        [start_size_mm[0] * k, start_size_mm[1] * k]
    } else {
        [2.0 * u, 2.0 * v]
    };
    clamp_plane_size(raw).unwrap_or(start_size_mm)
}

/// Screen positions of the four card corners (`None` = behind the camera).
pub fn corners_px(camera: &OrbitCamera, vp: Vec2, frame: &PlaneFrame3, bounds_mm: [f64; 4]) -> [Option<Vec2>; 4] {
    plane_card_corners_uv(bounds_mm).map(|uv| camera.project_world_to_screen(frame.to_world(uv), vp).map(|(p, _)| p))
}

/// The datum display table with the live drag / pending bounds applied.
pub fn effective_datum_display(ui_state: &ClientUiState) -> Vec<DatumDisplay> {
    let mut t = ui_state.snapshot.datum_display.clone();
    for kind in DatumKind::PLANES {
        if let Some(b) = ui_state.plane_resize.override_for(PlaneTarget::Datum(kind)) {
            apply_datum_plane_bounds(&mut t, kind, b);
        }
    }
    t
}

/// Applies the live drag / pending bounds to a user plane about to be drawn or picked.
pub fn apply_user_override(ui_state: &ClientUiState, plane: &mut PlaneData) {
    if let Some(b) = ui_state.plane_resize.override_for(PlaneTarget::User(plane.id)) {
        plane.set_display_bounds(b);
    }
}

/// Visible plane cards that currently carry handles: selected, hovered, or the plane whose
/// corner was hovered last (so the handle does not vanish when the cursor leaves the card).
fn handle_cards(ui_state: &ClientUiState) -> Vec<(PlaneTarget, PlaneFrame3, [f64; 4])> {
    let sticky = ui_state.plane_resize.drag.map(|d| d.hit.target).or(ui_state.plane_resize.hover.map(|h| h.target));
    let wanted = |t: PlaneTarget| {
        sticky == Some(t)
            || match t {
                PlaneTarget::Datum(k) => {
                    let p = k.plane();
                    (p.is_some() && (ui_state.selected_datum == p || ui_state.hovered_datum == p))
                        || ui_state.selected_datums.contains(&k)
                }
                PlaneTarget::User(id) => {
                    ui_state.selected_custom_plane == Some(id)
                        || ui_state.hovered_custom_plane == Some(id)
                        || ui_state.selected_feature_ids.contains(&id)
                }
            }
    };
    all_cards(ui_state).into_iter().filter(|c| wanted(c.0)).collect()
}

/// Modes in which a viewport click picks something else (sketching, plane / axis / point
/// pickers, measure, mates): no handles, no resize.
fn handles_blocked(ui_state: &ClientUiState) -> bool {
    ui_state.active_sketch.is_some()
        || ui_state.selecting_sketch_plane
        || ui_state.plane_picking_base
        || ui_state.revolve_picking_axis
        || ui_state.measure_open
        || ui_state.assembly_mate_dialog.is_some()
        || ui_state.creating_mate_reference
        || ui_state.creating_mate_reference_part_studio
}

/// Every visible plane card with its effective bounds.
fn all_cards(ui_state: &ClientUiState) -> Vec<(PlaneTarget, PlaneFrame3, [f64; 4])> {
    if handles_blocked(ui_state) {
        return Vec::new();
    }
    let table = effective_datum_display(ui_state);
    let mut out = Vec::new();
    for kind in DatumKind::PLANES {
        let Some(plane) = kind.plane() else { continue };
        if ui_state.is_datum_visible(plane) {
            out.push((PlaneTarget::Datum(kind), PlaneFrame3::from_datum(plane), datum_plane_bounds(&table, kind)));
        }
    }
    if !ui_state.snapshot.is_assembly {
        for f in &ui_state.snapshot.features {
            if let FeatureNode::Plane(p) = f
                && p.visible
            {
                let t = PlaneTarget::User(p.id);
                out.push((t, p.frame, ui_state.plane_resize.override_for(t).unwrap_or(p.display_bounds())));
            }
        }
    }
    out
}

/// Corner under the cursor on ANY visible card (a hovered corner then shows its handles even
/// when a face in front suppressed the plane hover, or in assemblies).
fn hit_test(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2) -> Option<(CornerHit, PlaneFrame3, [f64; 4])> {
    let (_, rd) = camera.screen_ray(cursor_px, vp);
    let mut best: Option<(f32, CornerHit, PlaneFrame3, [f64; 4])> = None;
    for (target, frame, bounds) in all_cards(ui_state) {
        if rd.dot(frame.normal).abs() < EDGE_ON_COS {
            continue;
        }
        let cps = corners_px(camera, vp, &frame, bounds);
        if let Some(corner) = nearest_corner(&cps, cursor_px, CORNER_PICK_RADIUS_PX) {
            let d = cps[corner].map_or(f32::MAX, |c| (c - cursor_px).length());
            if best.as_ref().is_none_or(|b| d < b.0) {
                best = Some((d, CornerHit { target, corner }, frame, bounds));
            }
        }
    }
    best.map(|(_, h, f, s)| (h, f, s))
}

/// Hover pass (no button down). Returns `true` when the hovered corner changed.
pub fn update_hover(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2) -> bool {
    let hover = if ui_state.is_read_only() { None } else { hit_test(ui_state, camera, cursor_px, vp).map(|h| h.0) };
    let changed = hover != ui_state.plane_resize.hover;
    ui_state.plane_resize.hover = hover;
    changed
}

/// Left press: starts a resize when a corner handle is under the cursor.
pub fn begin_drag(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2) -> bool {
    if ui_state.is_read_only() {
        return false;
    }
    let Some((hit, frame, bounds)) = hit_test(ui_state, camera, cursor_px, vp) else { return false };
    ui_state.plane_resize.hover = Some(hit);
    ui_state.plane_resize.drag = Some(PlaneResizeDrag { hit, frame, start_bounds_mm: bounds, bounds_mm: bounds });
    true
}

/// Mouse move with the button down. Returns `true` when a resize drag consumed it.
pub fn update_drag(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2) -> bool {
    let uniform = ui_state.shift_held;
    let symmetric = ui_state.ctrl_held;
    let Some(drag) = ui_state.plane_resize.drag.as_mut() else { return false };
    let (ro, rd) = camera.screen_ray(cursor_px, vp);
    // Near edge-on mid-drag the ray hits the plane far away: keep the last bounds.
    if rd.dot(drag.frame.normal).abs() >= EDGE_ON_COS
        && let Some((_, uv)) = drag.frame.intersect_ray_uv(ro, rd)
    {
        let start = drag.start_bounds_mm;
        drag.bounds_mm = if symmetric {
            let center = plane_bounds_center(start);
            let size = resize_from_corner(plane_bounds_size(start), drag.hit.corner, uv - DVec2::from_array(center), uniform);
            centered_plane_bounds(size, center)
        } else {
            drag_from_corner(start, drag.hit.corner, uv, uniform)
        };
        ui_state.overlay_dirty = true;
    }
    true
}

/// Left release: commits the drag as ONE request (one undo step). Returns `true` if a drag ended.
pub fn finish_drag(ui_state: &mut ClientUiState, rpc: &RpcClientHandle) -> bool {
    let Some(drag) = ui_state.plane_resize.drag.take() else { return false };
    ui_state.overlay_dirty = true;
    if drag.bounds_mm == drag.start_bounds_mm {
        return true;
    }
    let bounds_mm = drag.bounds_mm;
    rpc.send(bounds_request(ui_state, drag.hit.target, bounds_mm));
    ui_state.plane_resize.pending = Some((drag.hit.target, bounds_mm, ui_state.snapshot.epoch));
    true
}

fn bounds_request(ui_state: &ClientUiState, target: PlaneTarget, bounds_mm: [f64; 4]) -> ClientRequest {
    match target {
        PlaneTarget::Datum(kind) => ClientRequest::SetDatumDisplay {
            tab_id: ui_state.snapshot.active_tab_id,
            datums: vec![kind],
            name: None,
            visible: None,
            bounds_mm: Some(bounds_mm),
        },
        PlaneTarget::User(feature_id) => ClientRequest::SetPlaneDisplayBounds { feature_id, bounds_mm },
    }
}

/// Resets a plane card to the default size and position (context menu).
pub fn reset_size_request(ui_state: &ClientUiState, target: PlaneTarget) -> ClientRequest {
    bounds_request(ui_state, target, DEFAULT_PLANE_BOUNDS_MM)
}

/// Screen-space corner handles (constant pixel size) and the resize cursor.
pub fn draw_overlay(ctx: &egui::Context, ui_state: &ClientUiState, camera: &OrbitCamera, vp: Vec2) {
    let cards = handle_cards(ui_state);
    let st = &ui_state.plane_resize;
    let active = st.drag.map(|d| d.hit).or(st.hover);
    if cards.is_empty() && active.is_none() {
        return;
    }
    let painter = crate::widgets::viewport_painter(ctx, ui_state.viewport_rect, "plane_resize_handles");
    let ppp = ctx.pixels_per_point().max(0.01);
    let half = HANDLE_HALF_PX / ppp;
    for (target, frame, bounds) in &cards {
        let center_uv = DVec2::from_array(plane_bounds_center(*bounds));
        let center = camera.project_world_to_screen(frame.to_world(center_uv), vp).map(|(p, _)| p);
        for (i, c) in corners_px(camera, vp, frame, *bounds).iter().enumerate() {
            let Some(c) = c else { continue };
            let is_active = active == Some(CornerHit { target: *target, corner: i });
            let pos = egui::pos2(c.x / ppp, c.y / ppp);
            let h = if is_active { half * 1.4 } else { half };
            let rect = egui::Rect::from_center_size(pos, egui::vec2(2.0 * h, 2.0 * h));
            let fill = if is_active { egui::Color32::from_rgb(250, 165, 40) } else { egui::Color32::from_rgb(235, 240, 248) };
            painter.rect_filled(rect, 0.0_f32, fill);
            painter.rect_stroke(rect, 0.0_f32, egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(30, 34, 40)), egui::StrokeKind::Outside);
            if is_active {
                let diag_down = center.is_none_or(|m| (c.x - m.x) * (c.y - m.y) >= 0.0);
                ctx.set_cursor_icon(if diag_down { egui::CursorIcon::ResizeNwSe } else { egui::CursorIcon::ResizeNeSw });
            }
        }
    }
    if let Some(d) = &st.drag {
        let [w, h] = plane_bounds_size(d.bounds_mm);
        let label = format!("{w:.1} x {h:.1} mm");
        if let Some(p) = ctx.pointer_latest_pos() {
            painter.text(p + egui::vec2(14.0, 10.0), egui::Align2::LEFT_TOP, label, egui::FontId::proportional(12.0), egui::Color32::WHITE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_corner_respects_pixel_radius() {
        let c = [Some(Vec2::new(100.0, 100.0)), Some(Vec2::new(200.0, 100.0)), None, Some(Vec2::new(104.0, 104.0))];
        assert_eq!(nearest_corner(&c, Vec2::new(103.0, 103.0), 9.0), Some(3), "closest wins");
        assert_eq!(nearest_corner(&c, Vec2::new(90.0, 100.0), 9.0), None, "10 px away: outside radius");
        assert_eq!(nearest_corner(&c, Vec2::new(91.5, 100.0), 9.0), Some(0), "8.5 px away: inside");
        assert_eq!(nearest_corner(&c, Vec2::new(195.0, 104.0), 9.0), Some(1));
        assert_eq!(nearest_corner(&[None; 4], Vec2::ZERO, 9.0), None);
    }

    #[test]
    fn per_axis_drag_keeps_opposite_corner_fixed() {
        let start = [-55.0, -55.0, 55.0, 55.0];
        // Corner 2 (+u,+v) dragged to (80, 20): corner 0 stays at (-55, -55).
        assert_eq!(drag_from_corner(start, 2, DVec2::new(80.0, 20.0), false), [-55.0, -55.0, 80.0, 20.0]);
        // Corner 0 (-u,-v) dragged to (-30, -70): corner 2 stays at (55, 55).
        assert_eq!(drag_from_corner(start, 0, DVec2::new(-30.0, -70.0), false), [-30.0, -70.0, 55.0, 55.0]);
        // Past the opposite corner: clamped to the minimum, never flipped; corner 3 stays fixed.
        let min = inventia_protocol::datum::MIN_PLANE_SIZE_MM;
        let b = drag_from_corner(start, 1, DVec2::new(-80.0, 80.0), false);
        assert_eq!(b, [-55.0, 55.0 - min, -55.0 + min, 55.0]);
    }

    #[test]
    fn shift_resize_keeps_aspect_ratio() {
        let s = resize_from_corner([200.0, 100.0], 2, DVec2::new(200.0, 100.0), true);
        assert!((s[0] - 400.0).abs() < 1e-9 && (s[1] - 200.0).abs() < 1e-9);
        // Off-diagonal cursor: projected onto the diagonal, ratio preserved.
        let s = resize_from_corner([200.0, 100.0], 3, DVec2::new(-150.0, 10.0), true);
        assert!((s[0] / s[1] - 2.0).abs() < 1e-9);
    }

    #[test]
    fn corners_project_to_pixels() {
        let mut cam = OrbitCamera { distance_mm: 300.0, ..Default::default() };
        cam.view_normal_to(PlaneFrame3::default());
        let vp = Vec2::new(800.0, 600.0);
        let cps = corners_px(&cam, vp, &PlaneFrame3::default(), [0.0, 0.0, 100.0, 50.0]);
        let c: Vec<Vec2> = cps.iter().map(|c| c.expect("in front")).collect();
        // Card not centred on the frame origin: its min corner sits at the viewport centre
        // (where the origin projects), the card itself off-centre, wider than tall.
        assert!((c[0] - vp * 0.5).length() < 1.0);
        assert!((c[2] - vp * 0.5).length() > 10.0);

        let w = (c[1] - c[0]).length();
        let h = (c[3] - c[0]).length();
        assert!((w / h - 2.0).abs() < 0.01, "w {w} h {h}");
        // A cursor 3 px off corner 2 hits it; 20 px off does not.
        assert_eq!(nearest_corner(&cps, c[2] + Vec2::new(3.0, 0.0), CORNER_PICK_RADIUS_PX), Some(2));
        assert_eq!(nearest_corner(&cps, c[2] + Vec2::new(20.0, 0.0), CORNER_PICK_RADIUS_PX), None);
    }
}
