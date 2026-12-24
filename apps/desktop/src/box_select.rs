#![forbid(unsafe_code)]
//! Rectangle (box) selection in Part Studios (parts) and assemblies (instances).
//!
//! Binding: plain LEFT-drag that STARTS ON EMPTY VIEWPORT SPACE (no face / edge / vertex /
//! instance / plane under the cursor), outside dialog picking modes. In sketch mode (Select, no
//! constraint tool) the same rectangle and overlay select sketch points / curves instead: the
//! session applies it (`ActiveSketchSession::select_in_region`).
//! Left-drag on geometry keeps its existing meaning (direct instance drag in assemblies), and
//! no camera binding of the Onshape / SolidWorks / Fusion schemes uses the left button, so
//! nothing conflicts. A press that moves less than [`DRAG_THRESHOLD_PX`] is a plain click
//! (clears the selection, exactly as before).
//!
//! * Left -> right: window (only entities completely inside; solid outline, blue tint).
//! * Right -> left: crossing (everything touched; dashed outline, green tint).
//! * Plain replaces, Shift adds, Ctrl toggles.
//! * Hidden entities are never selected; occluded ones are (standard CAD behaviour).
//! * The full query runs on release via the BVHs ([`PickScene::box_select`]); while dragging
//!   a live count is refreshed at most every [`PREVIEW_INTERVAL`].

use std::time::{Duration, Instant};

use inventia_math::{DMat4, Vec2};
use inventia_protocol::PartId;
use inventia_render::OrbitCamera;
use inventia_render::scene_pick::{BoxSelectMode, SelectionFrustum, mesh_in_selection};
use inventia_render::{DrawableKind, PickScene};

use crate::ui_state::ClientUiState;

pub const DRAG_THRESHOLD_PX: f32 = 5.0;
pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SelectCombine {
    Replace,
    Add,
    Toggle,
}

impl SelectCombine {
    pub fn from_modifiers(shift: bool, ctrl: bool) -> Self {
        if ctrl {
            Self::Toggle
        } else if shift {
            Self::Add
        } else {
            Self::Replace
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoxSelectState {
    pub start_px: Vec2,
    pub current_px: Vec2,
    /// Became a drag (moved past the threshold).
    pub active: bool,
    pub combine: SelectCombine,
    pub camera: OrbitCamera,
    pub viewport: Vec2,
    pub preview_count: Option<usize>,
    last_preview: Option<Instant>,
}

impl BoxSelectState {
    pub fn new(start_px: Vec2, combine: SelectCombine, camera: OrbitCamera, viewport: Vec2) -> Self {
        Self { start_px, current_px: start_px, active: false, combine, camera, viewport, preview_count: None, last_preview: None }
    }

    pub fn mode(&self) -> BoxSelectMode {
        BoxSelectMode::from_drag(self.start_px, self.current_px)
    }

    pub fn frustum(&self) -> SelectionFrustum {
        SelectionFrustum::from_screen_rect(&self.camera, self.viewport, self.start_px, self.current_px)
    }
}

/// Entities hit by a box.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoxHits {
    pub instances: Vec<u64>,
    pub parts: Vec<PartId>,
}

impl BoxHits {
    pub fn len(&self) -> usize {
        self.instances.len() + self.parts.len()
    }
}

/// Merges `hits` into `current` with CAD modifier semantics.
pub fn combine_ids<T: PartialEq + Copy>(current: &mut Vec<T>, hits: &[T], combine: SelectCombine) {
    match combine {
        SelectCombine::Replace => {
            current.clear();
            current.extend_from_slice(hits);
        }
        SelectCombine::Add => {
            for h in hits {
                if !current.contains(h) {
                    current.push(*h);
                }
            }
        }
        SelectCombine::Toggle => {
            for h in hits {
                if let Some(pos) = current.iter().position(|c| c == h) {
                    current.remove(pos);
                } else {
                    current.push(*h);
                }
            }
        }
    }
}

fn hits_from_pick_scene(ps: &PickScene, fr: &SelectionFrustum, mode: BoxSelectMode) -> BoxHits {
    let mut hits = BoxHits::default();
    for i in ps.box_select(fr, mode) {
        match ps.instances()[i].kind {
            DrawableKind::Instance { instance_id } => hits.instances.push(instance_id),
            DrawableKind::Part { part_id, .. } if part_id != crate::scene_sync::SCENE_FALLBACK_PART_ID => hits.parts.push(part_id),
            _ => {}
        }
    }
    hits
}

fn mesh_hit(fr: &SelectionFrustum, model: &DMat4, mesh: &inventia_protocol::BRepSceneMesh, mode: BoxSelectMode) -> bool {
    let segs: Vec<([f32; 3], [f32; 3])> =
        mesh.edges.iter().flat_map(|e| e.points_mm.windows(2).map(|w| (w[0], w[1]))).collect();
    mesh_in_selection(fr, model, &mesh.positions_mm, &mesh.indices, &segs, mode)
}

/// Runs the box query: BVH-accelerated when the published pick scene matches the snapshot,
/// brute force over the snapshot meshes otherwise.
pub fn query(ui_state: &ClientUiState, fr: &SelectionFrustum, mode: BoxSelectMode) -> BoxHits {
    let snap = &ui_state.snapshot;
    if snap.is_assembly {
        if let Some(ps) = crate::viewport_input::scene_for_instances(snap.assembly_instances.iter()) {
            return hits_from_pick_scene(&ps, fr, mode);
        }
        let mut hits = BoxHits::default();
        for inst in snap.assembly_instances.iter().filter(|i| i.visible) {
            if let Some(part) = crate::measure::instance_part(ui_state, inst) {
                let m = crate::assembly_drag::pose_matrix(inst.translation_mm, inst.rotation_deg);
                if mesh_hit(fr, &m, &part.mesh, mode) {
                    hits.instances.push(inst.instance_id);
                }
            }
        }
        hits
    } else {
        if let Some(ps) = crate::viewport_input::scene_for_parts(&snap.parts) {
            return hits_from_pick_scene(&ps, fr, mode);
        }
        let mut hits = BoxHits::default();
        for part in snap.parts.iter().filter(|p| p.visible) {
            if mesh_hit(fr, &DMat4::IDENTITY, &part.mesh, mode) {
                hits.parts.push(part.part_id);
            }
        }
        hits
    }
}

/// Mouse moved with a pending / active box. Returns `true` if the box is (now) active.
pub fn update(ui_state: &mut ClientUiState, camera: &OrbitCamera, cursor_px: Vec2, vp: Vec2) -> bool {
    let Some(mut st) = ui_state.box_select.take() else { return false };
    st.current_px = cursor_px;
    st.camera = camera.clone();
    st.viewport = vp;
    if !st.active && (cursor_px - st.start_px).length() >= DRAG_THRESHOLD_PX {
        st.active = true;
    }
    if st.active && st.last_preview.is_none_or(|t| t.elapsed() >= PREVIEW_INTERVAL) {
        st.preview_count = Some(query(ui_state, &st.frustum(), st.mode()).len());
        st.last_preview = Some(Instant::now());
    }
    let active = st.active;
    ui_state.box_select = Some(st);
    ui_state.overlay_dirty = true;
    active
}

/// Applies a finished box to the selection.
pub fn apply(ui_state: &mut ClientUiState, st: &BoxSelectState) {
    let hits = query(ui_state, &st.frustum(), st.mode());
    if ui_state.snapshot.is_assembly {
        combine_ids(&mut ui_state.selected_instance_ids, &hits.instances, st.combine);
        ui_state.selected_instance_id = ui_state.selected_instance_ids.last().copied();
    } else {
        combine_ids(&mut ui_state.selected_part_ids, &hits.parts, st.combine);
        ui_state.selected_part_id = ui_state.selected_part_ids.last().copied();
    }
    if st.combine == SelectCombine::Replace {
        ui_state.selected_faces.clear();
        ui_state.selected_edges.clear();
        ui_state.selected_vertices_mm.clear();
        ui_state.clear_datum_selection();
    }
    ui_state.status_banner = format!(
        "{} selection: {} {}",
        match st.mode() {
            BoxSelectMode::Window => "Window",
            BoxSelectMode::Crossing => "Crossing",
        },
        hits.len(),
        if ui_state.snapshot.is_assembly { "instance(s)" } else { "part(s)" }
    );
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

/// Viewport overlay: the selection rectangle (and the orbit pivot marker). Called once per
/// frame from the UI pass.
pub fn draw_overlay(ctx: &egui::Context, ui_state: &ClientUiState, camera: &OrbitCamera, vp: Vec2) {
    let painter = crate::widgets::viewport_painter(ctx, ui_state.viewport_rect, "viewport_box_select");
    let ppp = ctx.pixels_per_point().max(0.01);
    crate::view_nav::draw_pivot_marker(&painter, ui_state, camera, vp, ppp);
    let Some(st) = ui_state.box_select.as_ref().filter(|s| s.active) else { return };
    let a = egui::pos2(st.start_px.x / ppp, st.start_px.y / ppp);
    let b = egui::pos2(st.current_px.x / ppp, st.current_px.y / ppp);
    let rect = egui::Rect::from_two_pos(a, b);
    let (fill, stroke_col) = match st.mode() {
        BoxSelectMode::Window => (egui::Color32::from_rgba_unmultiplied(64, 140, 255, 40), egui::Color32::from_rgb(90, 160, 255)),
        BoxSelectMode::Crossing => (egui::Color32::from_rgba_unmultiplied(80, 210, 120, 40), egui::Color32::from_rgb(100, 220, 140)),
    };
    painter.rect_filled(rect, 0.0, fill);
    let stroke = egui::Stroke::new(1.2_f32, stroke_col);
    let corners = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom(), rect.left_top()];
    match st.mode() {
        BoxSelectMode::Window => {
            for w in corners.windows(2) {
                painter.line_segment([w[0], w[1]], stroke);
            }
        }
        BoxSelectMode::Crossing => {
            for w in corners.windows(2) {
                painter.extend(egui::Shape::dashed_line(&[w[0], w[1]], stroke, 6.0, 4.0));
            }
        }
    }
    if let Some(n) = st.preview_count {
        painter.text(
            rect.right_bottom() + egui::vec2(6.0, 4.0),
            egui::Align2::LEFT_TOP,
            format!("{n}"),
            egui::FontId::proportional(12.0),
            stroke_col,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_semantics() {
        let mut sel = vec![1u64, 2, 3];
        combine_ids(&mut sel, &[3, 4], SelectCombine::Add);
        assert_eq!(sel, vec![1, 2, 3, 4]);
        combine_ids(&mut sel, &[1, 5], SelectCombine::Toggle);
        assert_eq!(sel, vec![2, 3, 4, 5]);
        combine_ids(&mut sel, &[9], SelectCombine::Replace);
        assert_eq!(sel, vec![9]);
        assert_eq!(SelectCombine::from_modifiers(true, false), SelectCombine::Add);
        assert_eq!(SelectCombine::from_modifiers(true, true), SelectCombine::Toggle);
        assert_eq!(SelectCombine::from_modifiers(false, false), SelectCombine::Replace);
    }

    #[test]
    fn snapshot_fallback_query_window_and_crossing() {
        use crate::assembly_drag::tests::inst;
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry {
            tab_id: 1,
            tab_name: "P".into(),
            part: crate::measure::tests::plate_part(),
            instance_id: None,
        }];
        // Plate is [0,10]^2. Instance 1 inside the box, 2 straddling, 3 hidden.
        let mut hidden = inst(3, [-5.0, -5.0, 0.0], [0.0; 3]);
        hidden.visible = false;
        ui.snapshot.assembly_instances = vec![inst(1, [-5.0, -5.0, 0.0], [0.0; 3]), inst(2, [15.0, 0.0, 0.0], [0.0, 0.0, 30.0]), hidden];
        let mut cam = OrbitCamera { target: inventia_math::Vec3::ZERO, distance_mm: 200.0, ..Default::default() };
        cam.set_view_direction(inventia_math::Vec3::new(0.0, -0.001, 1.0));
        let vp = Vec2::new(800.0, 600.0);
        let p = |x: f64, y: f64| cam.project_world_to_screen(inventia_math::DVec3::new(x, y, 0.0), vp).expect("visible").0;
        let fr = SelectionFrustum::from_screen_rect(&cam, vp, p(-20.0, 8.0), p(20.0, -25.0));
        // No published pick scene in unit tests: exercises the brute-force path.
        assert!(crate::scene_sync::current_pick_scene().is_none());
        assert_eq!(query(&ui, &fr, BoxSelectMode::Window).instances, vec![1]);
        assert_eq!(query(&ui, &fr, BoxSelectMode::Crossing).instances, vec![1, 2]);
    }
}
