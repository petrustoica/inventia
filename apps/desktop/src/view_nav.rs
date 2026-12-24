#![forbid(unsafe_code)]
//! Orbit about the cursor and zoom toward the cursor.
//!
//! * At the start of an orbit gesture the pivot is the model point under the cursor
//!   (`PickScene::pick_face`), else the nearest visible edge point within
//!   [`PIVOT_SEARCH_PX`], else (assembly without visible instances) the world origin, else the
//!   previous pivot if it is still on screen, else the scene center moved onto the current
//!   target depth. The camera math
//!   (`OrbitCamera::orbit_about`) keeps the pivot fixed on screen, and choosing a pivot
//!   never moves the camera, so the view does not jump when the orbit starts.
//! * A gesture is "new" when the orbit callback was not invoked for the previous cursor
//!   position or after a pause; no extra mouse-button hooks are needed.
//! * Zoom anchors on the model point under the cursor when there is one.

use std::time::{Duration, Instant};

use inventia_math::{DVec3, Vec2};
use inventia_render::OrbitCamera;

use crate::ui_state::ClientUiState;

/// Pixel radius searched for geometry when the cursor is not over a face.
pub const PIVOT_SEARCH_PX: f32 = 40.0;
/// A pause longer than this starts a new orbit gesture.
const GESTURE_GAP: Duration = Duration::from_millis(250);
/// How long the pivot marker stays visible after the last orbit step.
pub const MARKER_LINGER: Duration = Duration::from_millis(350);

#[derive(Clone, Debug, Default)]
pub struct OrbitNavState {
    /// Pivot of the current / last orbit gesture (world mm).
    pub pivot: Option<DVec3>,
    last_cursor: Option<Vec2>,
    last_step: Option<Instant>,
}

impl OrbitNavState {
    /// Pivot to draw as a marker (only while orbiting).
    pub fn marker(&self) -> Option<DVec3> {
        self.pivot.filter(|_| self.last_step.is_some_and(|t| t.elapsed() < MARKER_LINGER))
    }

    fn is_new_gesture(&self, cursor_px: Vec2, delta: Vec2) -> bool {
        let continuous = self.last_cursor.is_some_and(|c| (c - (cursor_px - delta)).length() < 0.5);
        let recent = self.last_step.is_some_and(|t| t.elapsed() < GESTURE_GAP);
        !(continuous && recent)
    }
}

fn on_screen(camera: &OrbitCamera, vp: Vec2, p: DVec3) -> bool {
    camera
        .project_world_to_screen(p, vp)
        .is_some_and(|(s, _)| s.x >= 0.0 && s.y >= 0.0 && s.x <= vp.x && s.y <= vp.y)
}

/// Point on the view-aligned plane through the camera target closest to `p`.
pub fn onto_target_depth(camera: &OrbitCamera, p: DVec3) -> DVec3 {
    let (_, _, d) = camera.basis();
    let n = d.as_dvec3();
    let t = camera.target.as_dvec3();
    p - n * (p - t).dot(n)
}

/// Orbit pivot for a gesture starting at `cursor_px` (see the module docs).
pub fn choose_pivot(ui_state: &ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2, previous: Option<DVec3>) -> DVec3 {
    if let Some(ps) = crate::scene_sync::current_pick_scene()
        && let Some(p) = ps.nearest_point_to_cursor(camera, cursor_px, vp, PIVOT_SEARCH_PX)
    {
        return p;
    }
    // An assembly with nothing (visible) in it has no geometry to guide the pivot: orbit about
    // the world origin, never about a point left over from another tab.
    if ui_state.snapshot.is_assembly && !ui_state.snapshot.assembly_instances.iter().any(|i| i.visible) {
        return DVec3::ZERO;
    }
    if let Some(p) = previous.filter(|p| on_screen(camera, vp, *p)) {
        return p;
    }
    match ui_state.snapshot.scene.bounds.filter(|b| b.is_valid()) {
        Some(b) => onto_target_depth(camera, b.center().as_dvec3()),
        None => camera.target.as_dvec3(),
    }
}

/// Orbit step for the active control scheme. `about_cursor = false` keeps the classic
/// orbit around the camera target.
pub fn orbit_camera(ui_state: &mut ClientUiState, camera: &mut OrbitCamera, cursor_px: Vec2, delta: Vec2, vp: Vec2, about_cursor: bool) {
    if !about_cursor {
        camera.orbit(delta);
        return;
    }
    let nav = &ui_state.orbit_nav;
    let pivot = if nav.is_new_gesture(cursor_px, delta) || nav.pivot.is_none() {
        // The pick uses the position where the gesture started.
        let p = choose_pivot(ui_state, camera, cursor_px - delta, vp, ui_state.orbit_nav.pivot);
        ui_state.orbit_nav.pivot = Some(p);
        p
    } else {
        nav.pivot.unwrap_or(camera.target.as_dvec3())
    };
    camera.orbit_about(delta, pivot);
    let nav = &mut ui_state.orbit_nav;
    nav.last_cursor = Some(cursor_px);
    nav.last_step = Some(Instant::now());
    ui_state.overlay_dirty = true;
}

/// Wheel zoom toward the model point under the cursor (or the target-depth plane).
pub fn zoom_camera(camera: &mut OrbitCamera, lines: f32, cursor_px: Vec2, vp: Vec2, about_cursor: bool) {
    let anchor = if about_cursor {
        crate::scene_sync::current_pick_scene().and_then(|ps| {
            let (ro, rd) = camera.screen_ray(cursor_px, vp);
            ps.pick_face(ro, rd).map(|h| h.hit_world_mm)
        })
    } else {
        None
    };
    match anchor {
        Some(a) => camera.zoom_at_cursor_about(lines, cursor_px, vp, a),
        None => camera.zoom_at_cursor(lines, cursor_px, vp),
    }
}

/// Small pivot marker (ring + cross) while orbiting. Plain shapes only (no glyphs).
pub fn draw_pivot_marker(painter: &egui::Painter, ui_state: &ClientUiState, camera: &OrbitCamera, vp: Vec2, ppp: f32) {
    let Some(p) = ui_state.orbit_nav.marker() else { return };
    let Some((s, _)) = camera.project_world_to_screen(p, vp) else { return };
    let c = egui::pos2(s.x / ppp, s.y / ppp);
    let stroke = egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(255, 196, 64));
    painter.circle_stroke(c, 6.0, stroke);
    painter.line_segment([c - egui::vec2(10.0, 0.0), c + egui::vec2(10.0, 0.0)], stroke);
    painter.line_segment([c - egui::vec2(0.0, 10.0), c + egui::vec2(0.0, 10.0)], stroke);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_with_cursor_pivot_keeps_pivot_on_screen_without_jump() {
        let vp = Vec2::new(1280.0, 720.0);
        let mut ui = ClientUiState::default();
        let mut cam = OrbitCamera { distance_mm: 300.0, orthographic: false, ..Default::default() };
        // No scene: pivot falls back to the target-depth / target.
        let start = cam.clone();
        orbit_camera(&mut ui, &mut cam, Vec2::new(640.0, 360.0), Vec2::ZERO, vp, true);
        assert!((cam.target - start.target).length() < 1e-5, "choosing a pivot must not move the camera");
        let pivot = ui.orbit_nav.pivot.expect("pivot chosen");
        let (s0, _) = cam.project_world_to_screen(pivot, vp).expect("visible");
        let mut cursor = Vec2::new(640.0, 360.0);
        for step in [Vec2::new(5.0, 2.0), Vec2::new(8.0, -3.0), Vec2::new(-4.0, 6.0)] {
            cursor += step;
            orbit_camera(&mut ui, &mut cam, cursor, step, vp, true);
            assert_eq!(ui.orbit_nav.pivot, Some(pivot), "same gesture keeps its pivot");
        }
        let (s1, _) = cam.project_world_to_screen(pivot, vp).expect("visible");
        assert!((s1 - s0).length() < 0.05);
    }

    /// An empty assembly orbits about the world origin, even when the previous pivot (a
    /// point from a Part Studio) is still on screen.
    #[test]
    fn empty_assembly_orbits_about_the_origin() {
        let vp = Vec2::new(1280.0, 720.0);
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        assert!(ui.snapshot.assembly_instances.is_empty());
        let cam = OrbitCamera { target: inventia_math::Vec3::new(40.0, 10.0, 5.0), distance_mm: 300.0, ..Default::default() };
        let previous = DVec3::new(40.0, 10.0, 5.0);
        assert!(on_screen(&cam, vp, previous), "the stale pivot is visible");
        let p = choose_pivot(&ui, &cam, Vec2::new(200.0, 150.0), vp, Some(previous));
        assert_eq!(p, DVec3::ZERO);

        // A Part Studio keeps the previous pivot.
        ui.snapshot.is_assembly = false;
        assert_eq!(choose_pivot(&ui, &cam, Vec2::new(200.0, 150.0), vp, Some(previous)), previous);
    }

    #[test]
    fn target_depth_projection_is_in_view_plane() {
        let cam = OrbitCamera::default();
        let p = onto_target_depth(&cam, DVec3::new(100.0, -40.0, 33.0));
        let (_, _, d) = cam.basis();
        assert!((p - cam.target.as_dvec3()).dot(d.as_dvec3()).abs() < 1e-4, "f32 basis");
    }
}
