#![forbid(unsafe_code)]

//! Hover list: ` (grave) or a long left press over the viewport opens a popup
//! at the cursor listing everything under it: faces, edges and vertices (`PickScene::pick_all`,
//! nearest first), datum and custom planes, mate references (Part Studio and Assembly), and in a sketch the
//! sketch points / curves. Hovering a row makes that entity the viewport hover (highlighted
//! like a viewport hover); clicking a row runs the viewport press + release with that entity
//! as the only hover, so it selects exactly as a viewport click on it would.

use web_time::{Duration, Instant};

use inventia_math::{DVec2, DVec3, DatumPlane, PlaneFrame3, Vec2};
use inventia_protocol::{DatumKind, EdgeRef, FeatureId, FeatureNode, PartId};
use inventia_render::{OrbitCamera, SceneHit};

use crate::rpc_client::RpcClientHandle;
use crate::selection::GeomOwner;
use crate::ui_state::{ClientUiState, MeasureEntity};
use crate::viewport_input::ViewportCursor;

/// Hold time of a still left press that opens the list.
pub const LONG_PRESS: Duration = Duration::from_millis(500);
/// Pointer travel (px) that turns a press into a drag (no long press).
pub const LONG_PRESS_SLOP_PX: f32 = 4.0;
/// Screen tolerance (px) for edges, vertices and connectors in the list.
const LIST_PICK_TOL_PX: f32 = 8.0;

/// One entity under the cursor.
#[derive(Clone, Debug, PartialEq)]
pub enum HoverItem {
    /// `hit_world_mm`: where the cursor ray meets the face (world).
    Face { owner: GeomOwner, part_id: PartId, face_id: u32, hit_world_mm: DVec3 },
    Edge { owner: GeomOwner, edge: EdgeRef },
    Vertex { owner: Option<GeomOwner>, point_mm: [f32; 3] },
    Datum(DatumPlane),
    CustomPlane(FeatureId),
    /// Mate reference (`MateReferenceDef::id`). `owner` / `frame` as `hovered_mate_reference`:
    /// Part Studio = (part id, world frame); Assembly = (instance id, frame in that instance's
    /// part) or (0, world frame) for the assembly's own connectors.
    MateReference { id: u64, owner: u64, frame: inventia_math::MateFrame },
    SketchPoint(usize),
    SketchCurve(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct HoverEntry {
    pub label: String,
    pub item: HoverItem,
    /// Camera depth (mm), for the nearest-first order.
    pub depth: f64,
}

/// The open list.
#[derive(Clone, Debug)]
pub struct HoverListState {
    /// Popup position (egui points).
    pub pos: egui::Pos2,
    pub cursor: ViewportCursor,
    pub entries: Vec<HoverEntry>,
    /// Row whose entity is the viewport hover now.
    pub hovered_row: Option<usize>,
    /// Set once no pointer button is down: the release of the long press that opened the
    /// list is not a click elsewhere (it would close the list at once).
    armed: bool,
}

/// A left press that may become a long press.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LongPress {
    start: Instant,
    pos: Vec2,
}

impl LongPress {
    pub fn new(now: Instant, pos: Vec2) -> Self {
        Self { start: now, pos }
    }

    /// The pointer left the slop radius: it is a drag, not a long press.
    pub fn moved(&self, pos: Vec2) -> bool {
        (pos - self.pos).length() > LONG_PRESS_SLOP_PX
    }

    pub fn due(&self, now: Instant) -> bool {
        now.duration_since(self.start) >= LONG_PRESS
    }
}

/// The selection a press may change (restored when the press turns into a long press).
#[derive(Clone, Debug, Default)]
pub struct SelectionSnapshot {
    selected_datum: Option<DatumPlane>,
    selected_datums: Vec<crate::selection::DatumKey>,
    selected_custom_plane: Option<FeatureId>,
    selected_faces: Vec<crate::selection::FaceKey>,
    selected_edges: Vec<crate::selection::EdgeKey>,
    selected_vertices_mm: Vec<[f32; 3]>,
    selected_regions: Vec<inventia_protocol::RegionRef>,
    selected_part_id: Option<PartId>,
    selected_part_ids: Vec<PartId>,
    selected_instance_id: Option<u64>,
    selected_instance_ids: Vec<u64>,
    selected_sketch_curves_3d: Vec<(FeatureId, u32)>,
    selected_connector_ids: Vec<u64>,
    measure_items: Vec<MeasureEntity>,
    sketch: Option<(Vec<u32>, Vec<usize>)>,
}

impl SelectionSnapshot {
    pub fn capture(ui: &ClientUiState) -> Self {
        Self {
            selected_datum: ui.selected_datum,
            selected_datums: ui.selected_datums.clone(),
            selected_custom_plane: ui.selected_custom_plane,
            selected_faces: ui.selected_faces.clone(),
            selected_edges: ui.selected_edges.clone(),
            selected_vertices_mm: ui.selected_vertices_mm.clone(),
            selected_regions: ui.selected_regions.clone(),
            selected_part_id: ui.selected_part_id,
            selected_part_ids: ui.selected_part_ids.clone(),
            selected_instance_id: ui.selected_instance_id,
            selected_instance_ids: ui.selected_instance_ids.clone(),
            selected_sketch_curves_3d: ui.selected_sketch_curves_3d.clone(),
            selected_connector_ids: ui.selected_connector_ids.clone(),
            measure_items: ui.measure_items.clone(),
            sketch: ui.active_sketch.as_ref().map(|s| (s.selected_curves.clone(), s.selected_points.clone())),
        }
    }

    pub fn restore(self, ui: &mut ClientUiState) {
        ui.selected_datum = self.selected_datum;
        ui.selected_datums = self.selected_datums;
        ui.selected_custom_plane = self.selected_custom_plane;
        ui.selected_faces = self.selected_faces;
        ui.selected_edges = self.selected_edges;
        ui.selected_vertices_mm = self.selected_vertices_mm;
        ui.selected_regions = self.selected_regions;
        ui.selected_part_id = self.selected_part_id;
        ui.selected_part_ids = self.selected_part_ids;
        ui.selected_instance_id = self.selected_instance_id;
        ui.selected_instance_ids = self.selected_instance_ids;
        ui.selected_sketch_curves_3d = self.selected_sketch_curves_3d;
        ui.selected_connector_ids = self.selected_connector_ids;
        ui.measure_items = self.measure_items;
        if let (Some(session), Some((curves, points))) = (&mut ui.active_sketch, self.sketch) {
            session.selected_curves = curves;
            session.selected_points = points;
        }
        ui.geometry_dirty = true;
        ui.overlay_dirty = true;
    }
}

fn owner_name(ui: &ClientUiState, owner: GeomOwner) -> String {
    match owner {
        GeomOwner::Instance(id) => ui
            .snapshot
            .assembly_instances
            .iter()
            .find(|i| i.instance_id == id)
            .map_or_else(|| format!("instance {id}"), |i| i.name.clone()),
        GeomOwner::Part(pid) => ui.snapshot.parts.iter().find(|p| p.part_id == pid).map_or_else(|| format!("part {pid}"), |p| p.name.clone()),
    }
}

fn owner_of(kind: inventia_render::DrawableKind) -> GeomOwner {
    match kind {
        inventia_render::DrawableKind::Instance { instance_id } => GeomOwner::Instance(instance_id),
        inventia_render::DrawableKind::Part { part_id, .. } => GeomOwner::Part(part_id),
    }
}

/// Faces, edges and vertices under the cursor, from the accelerated pick scene (or the nearest
/// face only, while no pick scene matches the snapshot).
fn model_entries(ui: &ClientUiState, camera: &OrbitCamera, c: ViewportCursor, out: &mut Vec<HoverEntry>) {
    let scene = if ui.snapshot.is_assembly {
        crate::viewport_input::scene_for_instances(ui.snapshot.assembly_instances.iter())
    } else {
        crate::viewport_input::scene_for_parts(&ui.snapshot.parts)
    };
    let Some(ps) = scene else {
        let (ro, rd) = camera.screen_ray(c.cursor_px, c.vp_size);
        let hit = if ui.snapshot.is_assembly {
            crate::viewport_input::pick_assembly_face(&crate::viewport_input::get_instances_with_parts(ui), ro, rd)
                .map(|(inst, pid, h)| (GeomOwner::Instance(inst), pid, h))
        } else {
            crate::viewport_input::pick_brep_face_from_parts(&ui.snapshot.parts, ro, rd).map(|(pid, h)| (GeomOwner::Part(pid), pid, h))
        };
        if let Some((owner, part_id, h)) = hit {
            let hit_world_mm = ro + rd * h.distance_mm;
            out.push(HoverEntry {
                label: format!("Face {} ({})", h.face_id, owner_name(ui, owner)),
                item: HoverItem::Face { owner, part_id, face_id: h.face_id, hit_world_mm },
                depth: h.distance_mm,
            });
        }
        return;
    };
    for hit in ps.pick_all(camera, c.cursor_px, c.vp_size, LIST_PICK_TOL_PX) {
        let depth = hit.distance_mm();
        match hit {
            SceneHit::Face(h) => {
                let owner = owner_of(h.kind);
                out.push(HoverEntry {
                    label: format!("Face {} ({})", h.face_id, owner_name(ui, owner)),
                    item: HoverItem::Face { owner, part_id: h.part_id, face_id: h.face_id, hit_world_mm: h.hit_world_mm },
                    depth,
                });
            }
            SceneHit::Edge(h) => {
                let owner = owner_of(h.kind);
                out.push(HoverEntry {
                    label: format!("Edge {} ({})", h.edge_ref.edge_id, owner_name(ui, owner)),
                    item: HoverItem::Edge { owner, edge: h.edge_ref },
                    depth,
                });
            }
            SceneHit::Vertex { hit, .. } => {
                let owner = hit.kind.map(owner_of);
                let p = hit.point_mm;
                let of = owner.map(|o| format!(" ({})", owner_name(ui, o))).unwrap_or_default();
                out.push(HoverEntry {
                    label: format!("Vertex [{:.1}, {:.1}, {:.1}]{of}", p.x, p.y, p.z),
                    item: HoverItem::Vertex { owner, point_mm: [p.x as f32, p.y as f32, p.z as f32] },
                    depth,
                });
            }
        }
    }
}

/// Camera depth of a point along the cursor ray at ray parameter `t`.
fn ray_depth(camera: &OrbitCamera, c: ViewportCursor, p: DVec3) -> f64 {
    camera.project_world_to_screen(p, c.vp_size).map_or(f64::INFINITY, |(_, d)| d)
}

/// Datum planes, custom planes and mate references (Part Studio and Assembly) under the cursor.
fn reference_entries(ui: &ClientUiState, camera: &OrbitCamera, c: ViewportCursor, out: &mut Vec<HoverEntry>) {
    let (ro, rd) = camera.screen_ray(c.cursor_px, c.vp_size);
    if ui.show_datums && !ui.snapshot.is_assembly {
        let display = crate::plane_resize::effective_datum_display(ui);
        for kind in DatumKind::PLANES {
            // One datum at a time: the picker returns the nearest visible card only.
            let only: Vec<_> = DatumKind::PLANES
                .iter()
                .map(|&k| {
                    let mut d = display.iter().find(|d| d.datum == k).cloned().unwrap_or(inventia_protocol::DatumDisplay {
                        datum: k,
                        name: None,
                        visible: None,
                        bounds_mm: None,
                    });
                    if k != kind {
                        d.visible = Some(false);
                    }
                    d
                })
                .collect();
            if let Some((plane, t)) = inventia_render::pick_datum_plane_ray_filtered(ro, rd, &only) {
                out.push(HoverEntry {
                    label: inventia_protocol::datum::datum_name(&display, kind),
                    item: HoverItem::Datum(plane),
                    depth: ray_depth(camera, c, ro + rd * t),
                });
            }
        }
    }
    if !ui.snapshot.is_assembly {
        for f in &ui.snapshot.features {
            if let FeatureNode::Plane(p) = f
                && let Some((id, t)) = inventia_render::pick_custom_plane(&[p], ro, rd)
            {
                out.push(HoverEntry { label: format!("Plane: {}", p.name), item: HoverItem::CustomPlane(id), depth: ray_depth(camera, c, ro + rd * t) });
            }
        }
        let parent_shown = |pid| ui.snapshot.parts.iter().find(|p| p.part_id == pid).is_none_or(|p| p.visible);
        if ui.show_mate_references {
            for mc in ui.snapshot.mate_references.iter().filter(|mc| mc.visible && parent_shown(mc.part_id)) {
                connector_entry(camera, c, mc, u64::from(mc.part_id), None, &ui.snapshot.parts, out);
            }
        }
    } else if ui.show_mate_references {
        // Assembly: what the overlay draws, the connectors of each shown instance's
        // part (placed by the instance) and the assembly's own (world frames, owner 0).
        for inst in ui.snapshot.assembly_instances.iter().filter(|i| i.visible) {
            let part = crate::scene_sync::catalog_entry_for_instance(&ui.snapshot.part_catalog, inst)
                .map(|e| &e.part)
                .or_else(|| ui.snapshot.parts.iter().find(|p| p.part_id == inst.source_part_id));
            let Some(part) = part else { continue };
            let m = inventia_render::assembly_instance_matrix(inst);
            for mc in part.mate_references.iter().filter(|mc| mc.visible) {
                connector_entry(camera, c, mc, inst.instance_id, Some((m, &inst.name)), &[], out);
            }
        }
        for mc in ui.snapshot.mate_references.iter().filter(|mc| mc.visible) {
            connector_entry(camera, c, mc, 0, None, &[], out);
        }
    }
}

/// Lists `mc` when its origin is within the pick tolerance of the cursor. `placed`: the
/// assembly instance matrix (and name) that puts the connector's part frame in the world.
fn connector_entry(
    camera: &OrbitCamera,
    c: ViewportCursor,
    mc: &inventia_protocol::MateReferenceDef,
    owner: u64,
    placed: Option<(inventia_math::Mat4, &str)>,
    parts: &[inventia_protocol::PartBody],
    out: &mut Vec<HoverEntry>,
) {
    let frame = mc.resolved_frame();
    let o = DVec3::from_array(frame.origin_local_mm);
    let world = placed.map_or(o, |(m, _)| m.transform_point3(o.as_vec3()).as_dvec3());
    if let Some((s, depth)) = camera.project_world_to_screen(world, c.vp_size)
        && (s - c.cursor_px).length() <= LIST_PICK_TOL_PX * 1.75
    {
        let of = match placed {
            Some((_, name)) => format!(" ({name})"),
            None => parts.iter().find(|p| p.part_id == mc.part_id).map(|p| format!(" ({})", p.name)).unwrap_or_default(),
        };
        out.push(HoverEntry {
            label: format!("Mate reference: {}{of}", mc.name),
            item: HoverItem::MateReference { id: mc.id, owner, frame },
            depth,
        });
    }
}

/// Sketch points and curves under the cursor in the active sketch (Select tool).
fn sketch_entries(ui: &ClientUiState, camera: &OrbitCamera, c: ViewportCursor, out: &mut Vec<HoverEntry>) {
    let Some(session) = &ui.active_sketch else { return };
    let frame: PlaneFrame3 = session.sketch.plane.frame();
    let (ro, rd) = camera.screen_ray(c.cursor_px, c.vp_size);
    let Some((t, uv)) = frame.intersect_ray_uv(ro, rd) else { return };
    let metrics = crate::viewport_input::sketch_view_metrics(camera, c.vp_size, ro + rd * t);
    let depth = ray_depth(camera, c, ro + rd * t);
    let (pt_tol, curve_tol) =
        (metrics.px(crate::sketch_session::POINT_SNAP_PX), metrics.px(crate::sketch_session::CURVE_SNAP_PX));
    let near = |p: DVec2| (p - uv).length();
    let mut points: Vec<(f64, usize)> =
        session.sketch.points.iter().enumerate().map(|(i, &p)| (near(p), i)).filter(|(d, _)| *d <= pt_tol).collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (d, i) in points {
        out.push(HoverEntry { label: format!("Sketch point {i}"), item: HoverItem::SketchPoint(i), depth: depth + d * 1e-6 });
    }
    let mut curves: Vec<(f64, u32, &'static str)> = session
        .sketch
        .curves
        .iter()
        .filter_map(|cv| {
            let (d, _) = crate::sketch_session::curve_closest_point(cv, &session.sketch.points, uv)?;
            let kind = match cv {
                inventia_math::SketchCurve::Line { .. } => "line",
                inventia_math::SketchCurve::Circle { .. } => "circle",
                _ => "curve",
            };
            (d <= curve_tol).then_some((d, cv.id(), kind))
        })
        .collect();
    curves.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (d, id, kind) in curves {
        out.push(HoverEntry { label: format!("Sketch {kind} {id}"), item: HoverItem::SketchCurve(id), depth: depth + 1e-3 + d * 1e-6 });
    }
}

/// Everything under the cursor, nearest first.
pub fn collect(ui: &ClientUiState, camera: &OrbitCamera, c: ViewportCursor) -> Vec<HoverEntry> {
    let mut out = Vec::new();
    if ui.active_sketch.is_some() {
        sketch_entries(ui, camera, c, &mut out);
    } else {
        model_entries(ui, camera, c, &mut out);
        reference_entries(ui, camera, c, &mut out);
    }
    out.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    out
}

/// Opens the list at the cursor (` key). Nothing under the cursor: a status message only.
pub fn open(ui: &mut ClientUiState, camera: &OrbitCamera, c: ViewportCursor) {
    let entries = collect(ui, camera, c);
    if entries.is_empty() {
        ui.hover_list = None;
        ui.status_banner = "Nothing under the cursor".into();
        return;
    }
    let ppp = ui.pixels_per_point.max(0.01);
    ui.hover_list = Some(HoverListState {
        pos: egui::pos2(c.cursor_px.x / ppp, c.cursor_px.y / ppp),
        cursor: c,
        entries,
        hovered_row: None,
        armed: false,
    });
}

/// A long press fired: undo what its press did (selection, armed drag / box), then open the
/// list at the press point. The release of this press is not a click (the caller skips it).
pub fn open_from_long_press(
    scene: &mut crate::scene_sync::ViewportScene,
    ui: &mut ClientUiState,
    rpc: &RpcClientHandle,
    camera: &OrbitCamera,
    before_press: SelectionSnapshot,
    c: ViewportCursor,
) {
    crate::assembly_drag::cancel_drag(ui, rpc);
    ui.box_select = None;
    ui.pending_mate_pick = None;
    ui.dragging_section_arrow = None;
    ui.plane_resize.drag = None;
    // The press is over: its (swallowed) release finishes nothing, a sketch forgets it.
    ui.viewport_left_pressed = false;
    if let Some(s) = &mut ui.active_sketch {
        s.abandon_press();
    }
    before_press.restore(ui);
    // While a button is down the pick scene is not rebuilt, and the press may have made it
    // stale (it selects). Without it the list would hold the nearest face only.
    scene.sync(ui);
    scene.publish_pick_scene(true, &ui.section_view);
    open(ui, camera, c);
}

/// Makes `item` the only viewport hover (what a hover pick on it would set).
pub fn set_hover(ui: &mut ClientUiState, item: &HoverItem) {
    crate::frame3d::clear_viewport_hover(ui);
    if let Some(s) = &mut ui.active_sketch {
        s.hovered_curve = None;
        s.hovered_point = None;
    }
    let inst = |o: GeomOwner| match o {
        GeomOwner::Instance(id) => Some(id),
        GeomOwner::Part(_) => None,
    };
    match item {
        HoverItem::Face { owner, face_id, .. } => {
            ui.hovered_face_id = Some(*face_id);
            match *owner {
                GeomOwner::Instance(id) => ui.hovered_instance_id = Some(id),
                GeomOwner::Part(pid) => ui.hovered_face_part_id = Some(pid),
            }
        }
        HoverItem::Edge { owner, edge } => {
            ui.hovered_edge = Some(*edge);
            ui.hovered_edge_instance_id = inst(*owner);
            ui.hovered_instance_id = inst(*owner);
        }
        HoverItem::Vertex { owner, point_mm } => {
            ui.hovered_vertex_mm = Some(*point_mm);
            ui.hovered_instance_id = owner.and_then(inst);
        }
        HoverItem::Datum(d) => ui.hovered_datum = Some(*d),
        HoverItem::CustomPlane(id) => ui.hovered_custom_plane = Some(*id),
        HoverItem::MateReference { owner, frame, .. } => ui.hovered_mate_reference = Some((*owner, *frame)),
        HoverItem::SketchPoint(i) => {
            if let Some(s) = &mut ui.active_sketch {
                s.hovered_point = Some(*i);
            }
        }
        HoverItem::SketchCurve(id) => {
            if let Some(s) = &mut ui.active_sketch {
                s.hovered_curve = Some(*id);
            }
        }
    }
    ui.overlay_dirty = true;
}

fn toggle<T: PartialEq>(v: &mut Vec<T>, item: T) {
    if let Some(pos) = v.iter().position(|x| *x == item) {
        v.remove(pos);
    } else {
        v.push(item);
    }
}

/// Clicks `item` like a viewport click on it: the press + release run with `item` as the only
/// hover and a pick ray that reaches `item` first (faces: starting on the face; everything
/// else: past the model, so no face in front of it is hit).
pub fn click(ui: &mut ClientUiState, rpc: &RpcClientHandle, camera: &mut OrbitCamera, c: ViewportCursor, item: &HoverItem) {
    set_hover(ui, item);
    match item {
        HoverItem::SketchPoint(i) => {
            if let Some(s) = &mut ui.active_sketch {
                toggle(&mut s.selected_points, *i);
            }
            ui.overlay_dirty = true;
            return;
        }
        HoverItem::SketchCurve(id) => {
            if let Some(s) = &mut ui.active_sketch {
                toggle(&mut s.selected_curves, *id);
            }
            ui.overlay_dirty = true;
            return;
        }
        HoverItem::MateReference { id, .. } => {
            let mode = crate::selection::ClickMode::from_modifiers(ui.ctrl_held, ui.shift_held);
            ui.click_connector(*id, mode);
            return;
        }
        _ => {}
    }
    let (_, rd) = camera.screen_ray(c.cursor_px, c.vp_size);
    let ro = match item {
        HoverItem::Face { hit_world_mm, .. } => *hit_world_mm - rd * 1e-3,
        _ => camera.eye_position().as_dvec3() + rd * 1.0e9,
    };
    let snap = (f64::from(camera.distance_mm) * 0.012).clamp(1e-4, 500.0);
    crate::viewport_input::handle_viewport_left_down_ray(ui, rpc, camera, c.cursor_px, c.vp_size, snap, ro, rd);
    crate::viewport_input::handle_viewport_left_up(ui, rpc, snap);
}

/// Draws the open list (egui popup at the cursor). Row hover = viewport hover; row click =
/// viewport click; Escape or a click elsewhere closes it.
pub fn draw(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle, camera: &mut OrbitCamera) {
    let Some(mut st) = ui_state.hover_list.take() else { return };
    let (down, released) = ctx.input(|i| (i.pointer.any_down(), i.pointer.any_released()));
    let was_armed = st.armed;
    st.armed |= !down && !released;
    let mut hovered: Option<usize> = None;
    let mut clicked: Option<usize> = None;
    let resp = egui::Area::new(egui::Id::new("viewport_hover_list"))
        .order(egui::Order::Foreground)
        .fixed_pos(st.pos + egui::vec2(8.0, 8.0))
        .constrain(true)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new("Under the cursor").small().weak());
                for (i, e) in st.entries.iter().enumerate() {
                    let r = ui.selectable_label(st.hovered_row == Some(i), &e.label);
                    if r.hovered() {
                        hovered = Some(i);
                    }
                    if r.clicked() {
                        clicked = Some(i);
                    }
                }
            });
        })
        .response;
    if let Some(i) = clicked {
        let (cursor, item) = (st.cursor, st.entries[i].item.clone());
        click(ui_state, rpc, camera, cursor, &item);
        return;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) || (was_armed && resp.clicked_elsewhere()) {
        crate::frame3d::clear_viewport_hover(ui_state);
        return;
    }
    if hovered != st.hovered_row {
        match hovered {
            Some(i) => set_hover(ui_state, &st.entries[i].item),
            None => {
                crate::frame3d::clear_viewport_hover(ui_state);
            }
        }
        st.hovered_row = hovered;
    }
    ui_state.hover_list = Some(st);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherState;
    use crate::profiler_window::ProfilerTelemetry;
    use crate::selection::FaceKey;
    use crate::test_ui::UiHarness;
    use crate::ui_panels::draw_ui;
    use inventia_protocol::{BRepSceneMesh, EdgePolyline, FaceDescriptor, FaceSurfaceKind, PartBody};
    use winit::keyboard::{KeyCode, ModifiersState};

    const VP: Vec2 = Vec2::new(1280.0, 800.0);

    /// A 10 x 10 plate at height `z` (face `face_id`, one edge).
    fn plate(part_id: PartId, name: &str, z: f32, face_id: u32) -> PartBody {
        let mesh = BRepSceneMesh {
            positions_mm: vec![[0.0, 0.0, z], [10.0, 0.0, z], [10.0, 10.0, z], [0.0, 10.0, z]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![face_id; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![FaceDescriptor {
                face_id,
                kind: FaceSurfaceKind::Plane { origin: DVec3::new(5.0, 5.0, f64::from(z)), normal: DVec3::Z },
                area_mm2: 100.0,
            }],
            edges: vec![EdgePolyline { edge_id: face_id + 100, part_id, local_edge_index: 0, points_mm: vec![[0.0, 0.0, z], [10.0, 0.0, z]] }],
            ..Default::default()
        };
        PartBody { part_id, name: name.into(), mesh: mesh.into(), ..crate::measure::tests::plate_part() }
    }

    /// Syncs the retained scene from the snapshot and publishes its pick scene (no GPU: the
    /// meshes are ingested on the workers and marked resident directly).
    fn publish_pick_scene(ui: &ClientUiState) -> crate::scene_sync::ViewportScene {
        let mut vs = crate::scene_sync::ViewportScene::new();
        vs.sync(ui);
        let t0 = Instant::now();
        while vs.scene.is_busy() && t0.elapsed() < Duration::from_secs(10) {
            vs.scene.poll_workers();
            vs.scene.mark_all_ready_resident();
            std::thread::yield_now();
        }
        vs.sync(ui);
        vs.publish_pick_scene(true, &ui.section_view);
        vs
    }

    /// Two plates stacked over the top datum, seen from above; the window centre looks at (5, 5).
    fn stacked_part_studio() -> (ClientUiState, OrbitCamera) {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![plate(1, "Lower", 0.0, 7), plate(2, "Upper", 5.0, 9)];
        let _ = publish_pick_scene(&ui);
        assert!(crate::viewport_input::scene_for_parts(&ui.snapshot.parts).is_some(), "pick scene published");
        let mut cam = OrbitCamera::default();
        cam.view_datum(DatumPlane::Top);
        cam.target = inventia_math::Vec3::new(5.0, 5.0, 0.0);
        cam.distance_mm = 60.0;
        (ui, cam)
    }

    fn centre() -> ViewportCursor {
        ViewportCursor { cursor_px: VP * 0.5, vp_size: VP }
    }

    fn press_grave(ui: &mut ClientUiState, cam: &mut OrbitCamera, cursor: Option<ViewportCursor>) {
        let rpc = RpcClientHandle::detached_for_test();
        let region = crate::view_fit::ViewportRegion::new(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0)), None);
        crate::viewport_input::handle_shortcut(ui, cam, &rpc, ModifiersState::empty(), KeyCode::Backquote, region, cursor);
    }

    struct Shell {
        launcher: LauncherState,
        telemetry: ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn shell() -> Shell {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        Shell { launcher, telemetry: ProfilerTelemetry::new(), rpc: RpcClientHandle::detached_for_test() }
    }

    fn row(h: &UiHarness, label: &str) -> egui::Rect {
        h.find_exact(label).unwrap_or_else(|| panic!("no row {label:?}: {:?}", h.texts_with_rects()))
    }

    #[test]
    fn grave_lists_everything_under_the_cursor_nearest_first() {
        let (mut ui, mut cam) = stacked_part_studio();
        press_grave(&mut ui, &mut cam, Some(centre()));
        let list = ui.hover_list.as_ref().expect("the list opens");
        let items: Vec<&HoverItem> = list.entries.iter().map(|e| &e.item).collect();
        let face = |pid: PartId, fid: u32| {
            items.iter().position(|i| matches!(i, HoverItem::Face { owner: GeomOwner::Part(p), face_id, .. } if *p == pid && *face_id == fid))
        };
        let (upper, lower) = (face(2, 9).expect("upper face listed"), face(1, 7).expect("hidden lower face listed"));
        assert!(upper < lower, "nearest first: {items:?}");
        assert!(items.iter().any(|i| matches!(i, HoverItem::Datum(DatumPlane::Top))), "the top datum plane: {items:?}");
        assert_eq!(list.pos, egui::pos2(640.0, 400.0), "at the cursor");
        // The cursor outside the viewport opens nothing.
        let (mut ui2, mut cam2) = stacked_part_studio();
        press_grave(&mut ui2, &mut cam2, None);
        assert!(ui2.hover_list.is_none());
    }

    #[test]
    fn hovering_a_row_highlights_it_and_clicking_selects_it_like_a_viewport_click() {
        let (mut ui, mut cam) = stacked_part_studio();
        let mut sh = shell();
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let mut draw = |ui: &mut ClientUiState, cam: &mut OrbitCamera, h: &mut UiHarness, ev: Vec<egui::Event>| {
            h.frame(ev, |ctx| draw_ui(ctx, ui, cam, &sh.rpc, &mut sh.launcher, &mut sh.telemetry));
        };
        draw(&mut ui, &mut cam, &mut h, Vec::new());
        press_grave(&mut ui, &mut cam, Some(centre()));
        for _ in 0..3 {
            draw(&mut ui, &mut cam, &mut h, Vec::new());
        }
        let upper = row(&h, "Face 9 (Upper)");
        let lower = row(&h, "Face 7 (Lower)");
        assert!(upper.top() < lower.top(), "nearest first in the popup");
        assert!(upper.left() >= 640.0 && upper.top() >= 400.0, "the popup opens at the cursor: {upper:?}");

        // Hover the hidden lower face row: it becomes the viewport hover.
        draw(&mut ui, &mut cam, &mut h, vec![egui::Event::PointerMoved(lower.center())]);
        draw(&mut ui, &mut cam, &mut h, Vec::new());
        assert_eq!((ui.hovered_face_id, ui.hovered_face_part_id), (Some(7), Some(1)), "row hover = viewport hover");
        assert_eq!(crate::frame3d::overlay_highlight_keys(&ui).0, 7, "highlighted in the viewport");

        // Click it: selected exactly like a viewport click on that face.
        let press = |pressed| egui::Event::PointerButton { pos: lower.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        draw(&mut ui, &mut cam, &mut h, vec![press(true)]);
        draw(&mut ui, &mut cam, &mut h, vec![press(false)]);
        draw(&mut ui, &mut cam, &mut h, Vec::new());
        assert!(ui.hover_list.is_none(), "the list closes after the click");
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 7)]);
        assert_eq!(ui.selected_part_ids, vec![1]);

        // The same selection a viewport click gives when the lower face is the one in front.
        let (mut ref_ui, mut ref_cam) = stacked_part_studio();
        ref_ui.snapshot.parts.retain(|p| p.part_id == 1);
        publish_pick_scene(&ref_ui);
        let rpc = RpcClientHandle::detached_for_test();
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ref_ui, &ref_cam, VP * 0.5, VP);
        crate::viewport_input::handle_viewport_left_down(&mut ref_ui, &rpc, &mut ref_cam, VP * 0.5, VP, 1.0);
        crate::viewport_input::handle_viewport_left_up(&mut ref_ui, &rpc, 1.0);
        assert_eq!(ref_ui.selected_faces, ui.selected_faces);
        assert_eq!(ref_ui.selected_part_ids, ui.selected_part_ids);
        assert_eq!(ref_ui.measure_items, ui.measure_items);
    }

    /// Opens the list over the stacked plates the way the app does (the viewport hover is on the
    /// nearest item when ` is pressed), then clicks the row labelled `label` in the popup.
    /// Returns the list rows (nearest first) that were shown.
    fn open_and_click_row(ui: &mut ClientUiState, cam: &mut OrbitCamera, label: &str) -> Vec<HoverItem> {
        let mut sh = shell();
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let mut draw = |ui: &mut ClientUiState, cam: &mut OrbitCamera, h: &mut UiHarness, ev: Vec<egui::Event>| {
            h.frame(ev, |ctx| draw_ui(ctx, ui, cam, &sh.rpc, &mut sh.launcher, &mut sh.telemetry));
        };
        draw(ui, cam, &mut h, vec![egui::Event::PointerMoved(egui::pos2(640.0, 400.0))]);
        crate::viewport_input::update_hover_and_sketch_cursor(ui, cam, VP * 0.5, VP);
        press_grave(ui, cam, Some(centre()));
        let items: Vec<HoverItem> = ui.hover_list.as_ref().expect("the list opens").entries.iter().map(|e| e.item.clone()).collect();
        for _ in 0..3 {
            draw(ui, cam, &mut h, Vec::new());
        }
        let at = row(&h, label).center();
        draw(ui, cam, &mut h, vec![egui::Event::PointerMoved(at)]);
        draw(ui, cam, &mut h, Vec::new());
        let press = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        draw(ui, cam, &mut h, vec![press(true)]);
        draw(ui, cam, &mut h, vec![press(false)]);
        for _ in 0..3 {
            draw(ui, cam, &mut h, Vec::new());
        }
        assert!(ui.hover_list.is_none(), "the list closes after the click");
        items
    }

    /// Clicking a row other than the first selects that row only; the first (nearest)
    /// item, highlighted when the list opened, stays unselected and the earlier selection stays.
    #[test]
    fn clicking_a_later_row_selects_only_that_row() {
        let (mut ui, mut cam) = stacked_part_studio();
        ui.selected_datums = vec![DatumKind::Origin];
        let items = open_and_click_row(&mut ui, &mut cam, "Face 7 (Lower)");
        assert!(items.len() >= 3, "three overlapping items: {items:?}");
        assert!(matches!(items[0], HoverItem::Face { face_id: 9, .. } | HoverItem::Edge { .. } | HoverItem::Vertex { .. }), "{items:?}");
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 7)], "only the clicked face");
        assert_eq!(ui.selected_part_ids, vec![1]);
        assert!(ui.selected_edges.is_empty() && ui.selected_vertices_mm.is_empty(), "nothing else is selected");
        assert_eq!(ui.selected_datums, vec![DatumKind::Origin], "the earlier selection is unchanged");
    }

    /// Clicking the first (highlighted) row selects it and keeps it selected.
    #[test]
    fn clicking_the_first_row_keeps_it_selected() {
        let (mut ui, mut cam) = stacked_part_studio();
        open_and_click_row(&mut ui, &mut cam, "Face 9 (Upper)");
        assert_eq!(ui.selected_faces, vec![FaceKey::part(2, 9)], "the first row is selected");
        assert_eq!(ui.selected_part_ids, vec![2]);
    }

    /// A sketch with point 0 at the window centre and lines 1 (0 -> 1) and 2 (0 -> 2) through it.
    fn sketching() -> (ClientUiState, OrbitCamera) {
        let (mut ui, cam) = stacked_part_studio();
        let mut sketch = inventia_protocol::SketchData::new(50, "Sketch 1".into(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(5.0, 5.0), DVec2::new(15.0, 5.0), DVec2::new(5.0, 15.0)];
        sketch.curves = vec![
            inventia_math::SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            inventia_math::SketchCurve::Line { id: 2, start_idx: 0, end_idx: 2 },
        ];
        ui.active_sketch = Some(crate::sketch_session::ActiveSketchSession::new(sketch));
        (ui, cam)
    }

    /// What the app does around a row click: the press lands on the popup (egui takes it, no
    /// viewport press), its release still finishes "the viewport interaction"
    /// (`handle_viewport_left_up`), then the popup reports the row click.
    fn app_row_click(ui: &mut ClientUiState, cam: &mut OrbitCamera, item: &HoverItem) {
        let rpc = RpcClientHandle::detached_for_test();
        crate::viewport_input::handle_viewport_left_up(ui, &rpc, 1.0);
        click(ui, &rpc, cam, centre(), item);
    }

    /// In a sketch: the cursor rests on point 0 (the first, highlighted item); ` then a
    /// click on line 2 selects line 2 only.
    #[test]
    fn a_row_click_in_a_sketch_selects_only_that_row() {
        let (mut ui, mut cam) = sketching();
        ui.active_sketch.as_mut().unwrap().selected_curves = vec![1];
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &cam, VP * 0.5, VP);
        press_grave(&mut ui, &mut cam, Some(centre()));
        let items: Vec<HoverItem> = ui.hover_list.as_ref().expect("the list opens").entries.iter().map(|e| e.item.clone()).collect();
        assert_eq!(items[0], HoverItem::SketchPoint(0), "{items:?}");
        app_row_click(&mut ui, &mut cam, &HoverItem::SketchCurve(2));
        let s = ui.active_sketch.as_ref().unwrap();
        assert!(s.selected_points.is_empty(), "the first item is not selected: {:?}", s.selected_points);
        assert_eq!(s.selected_curves, vec![1, 2], "line 2 added, line 1 (selected before) kept");
    }

    /// In a sketch: a click on the first (highlighted) row leaves it selected.
    #[test]
    fn the_first_row_click_in_a_sketch_keeps_it_selected() {
        let (mut ui, mut cam) = sketching();
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &cam, VP * 0.5, VP);
        press_grave(&mut ui, &mut cam, Some(centre()));
        app_row_click(&mut ui, &mut cam, &HoverItem::SketchPoint(0));
        assert_eq!(ui.active_sketch.as_ref().unwrap().selected_points, vec![0]);
    }

    /// The long-press variant: the press itself went to the sketch; after the list opens, a row
    /// click selects only that row.
    #[test]
    fn a_row_click_after_a_long_press_in_a_sketch_selects_only_that_row() {
        let (mut ui, mut cam) = sketching();
        let mut scene = publish_pick_scene(&ui);
        let rpc = RpcClientHandle::detached_for_test();
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &cam, VP * 0.5, VP);
        let before = SelectionSnapshot::capture(&ui);
        crate::viewport_input::handle_viewport_left_down(&mut ui, &rpc, &mut cam, VP * 0.5, VP, 1.0);
        open_from_long_press(&mut scene, &mut ui, &rpc, &cam, before, centre());
        // The long press's own release is swallowed by the app; then a row click.
        app_row_click(&mut ui, &mut cam, &HoverItem::SketchCurve(2));
        let s = ui.active_sketch.as_ref().unwrap();
        assert!(s.selected_points.is_empty(), "{:?}", s.selected_points);
        assert_eq!(s.selected_curves, vec![2]);
    }

    #[test]
    fn clicking_a_datum_row_selects_the_plane_behind_the_parts() {
        let (mut ui, mut cam) = stacked_part_studio();
        press_grave(&mut ui, &mut cam, Some(centre()));
        let entries = ui.hover_list.as_ref().unwrap().entries.clone();
        let datum = entries.iter().find(|e| e.item == HoverItem::Datum(DatumPlane::Top)).expect("top datum listed");
        let rpc = RpcClientHandle::detached_for_test();
        click(&mut ui, &rpc, &mut cam, centre(), &datum.item);
        assert_eq!(ui.selected_datum, Some(DatumPlane::Top));
        assert!(ui.selected_faces.is_empty(), "no face in front of the plane is picked");
    }

    /// The release of the long press that opened the list does not close it; a later click
    /// outside does.
    #[test]
    fn the_long_press_release_keeps_the_list_open() {
        let (mut ui, mut cam) = stacked_part_studio();
        let mut scene = publish_pick_scene(&ui);
        let mut sh = shell();
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let at = egui::pos2(640.0, 400.0);
        let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        let mut frame = |ui: &mut ClientUiState, cam: &mut OrbitCamera, ev: Vec<egui::Event>| {
            h.frame(ev, |ctx| draw_ui(ctx, ui, cam, &sh.rpc, &mut sh.launcher, &mut sh.telemetry));
        };
        frame(&mut ui, &mut cam, vec![egui::Event::PointerMoved(at)]);
        frame(&mut ui, &mut cam, vec![button(true)]);
        // Held: the long press fires and opens the list ...
        let rpc = RpcClientHandle::detached_for_test();
        let before = SelectionSnapshot::capture(&ui);
        open_from_long_press(&mut scene, &mut ui, &rpc, &cam, before, centre());
        frame(&mut ui, &mut cam, Vec::new());
        // ... and its release (a quick click for egui) leaves it open.
        frame(&mut ui, &mut cam, vec![button(false)]);
        frame(&mut ui, &mut cam, Vec::new());
        assert!(ui.hover_list.is_some(), "still open after the release");
        frame(&mut ui, &mut cam, vec![button(true)]);
        frame(&mut ui, &mut cam, vec![button(false)]);
        frame(&mut ui, &mut cam, Vec::new());
        assert!(ui.hover_list.is_none(), "a click outside closes it");
    }

    #[test]
    fn assembly_rows_select_the_hidden_instance_face() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog =
            vec![inventia_protocol::CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part: crate::measure::tests::plate_part(), instance_id: None }];
        use crate::assembly_drag::tests::inst;
        ui.snapshot.assembly_instances = vec![inst(1, [0.0; 3], [0.0; 3]), inst(2, [0.0, 0.0, 30.0], [0.0; 3])];
        let _ = publish_pick_scene(&ui);
        let mut cam = OrbitCamera::default();
        cam.view_datum(DatumPlane::Top);
        cam.target = inventia_math::Vec3::new(5.0, 5.0, 0.0);
        cam.distance_mm = 60.0;
        press_grave(&mut ui, &mut cam, Some(centre()));
        let entries = ui.hover_list.as_ref().expect("list opens").entries.clone();
        let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
        let (top, below) = (
            labels.iter().position(|l| *l == "Face 7 (I2)").expect("upper instance"),
            labels.iter().position(|l| *l == "Face 7 (I1)").expect("hidden instance"),
        );
        assert!(top < below, "{labels:?}");
        let rpc = RpcClientHandle::detached_for_test();
        click(&mut ui, &rpc, &mut cam, centre(), &entries[below].item);
        assert_eq!(ui.selected_faces, vec![FaceKey::instance(1, 7)], "the face of the hidden instance");
    }

    /// In an Assembly the list includes the mate references under the cursor (those of
    /// the instances' parts, placed by each instance, and the assembly's own); a click selects.
    #[test]
    fn assembly_lists_mate_references_and_a_click_selects_one() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        let mut part = crate::measure::tests::plate_part();
        let frame = inventia_math::MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        part.mate_references = vec![inventia_protocol::MateReferenceDef::new(41, "MC top".into(), 1, frame)];
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part, instance_id: None }];
        use crate::assembly_drag::tests::inst;
        ui.snapshot.assembly_instances = vec![inst(1, [0.0; 3], [0.0; 3]), inst(2, [0.0, 0.0, 30.0], [0.0; 3])];
        let own = inventia_math::MateFrame::new([5.0, 5.0, 10.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        ui.snapshot.mate_references = vec![inventia_protocol::MateReferenceDef::new(50, "Assembly MC".into(), 0, own)];
        let _ = publish_pick_scene(&ui);
        let mut cam = OrbitCamera::default();
        cam.view_datum(DatumPlane::Top);
        cam.target = inventia_math::Vec3::new(5.0, 5.0, 0.0);
        cam.distance_mm = 60.0;
        press_grave(&mut ui, &mut cam, Some(centre()));
        let entries = ui.hover_list.as_ref().expect("list opens").entries.clone();
        let connectors: Vec<(u64, u64)> = entries
            .iter()
            .filter_map(|e| match e.item {
                HoverItem::MateReference { id, owner, .. } => Some((id, owner)),
                _ => None,
            })
            .collect();
        assert_eq!(connectors, vec![(41, 2), (50, 0), (41, 1)], "nearest first: {entries:?}");
        let rpc = RpcClientHandle::detached_for_test();
        let row = entries.iter().find(|e| matches!(e.item, HoverItem::MateReference { owner: 1, .. })).unwrap();
        set_hover(&mut ui, &row.item);
        assert_eq!(ui.hovered_mate_reference, Some((1, frame)), "hovered on its instance");
        click(&mut ui, &rpc, &mut cam, centre(), &row.item);
        assert_eq!(ui.selected_connector_ids, vec![41]);
        ui.prune_stale_selection();
        assert_eq!(ui.selected_connector_ids, vec![41], "an instance part's connector stays selected");
    }

    #[test]
    fn a_long_still_press_opens_the_list_and_undoes_the_press() {
        let t0 = Instant::now();
        let lp = LongPress::new(t0, Vec2::new(100.0, 100.0));
        assert!(!lp.due(t0 + Duration::from_millis(200)));
        assert!(lp.due(t0 + LONG_PRESS));
        assert!(!lp.moved(Vec2::new(102.0, 101.0)), "within the slop");
        assert!(lp.moved(Vec2::new(110.0, 100.0)), "a drag");

        let (mut ui, mut cam) = stacked_part_studio();
        let mut scene = publish_pick_scene(&ui);
        press_grave(&mut ui, &mut cam, Some(centre()));
        let by_key = ui.hover_list.take().expect("list opens").entries;
        ui.selected_faces = vec![FaceKey::part(2, 9)];
        ui.selected_part_ids = vec![2];
        let before = SelectionSnapshot::capture(&ui);
        // The press itself (Part Studio clicks toggle on press) ...
        let rpc = RpcClientHandle::detached_for_test();
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &cam, VP * 0.5, VP);
        crate::viewport_input::handle_viewport_left_down(&mut ui, &rpc, &mut cam, VP * 0.5, VP, 1.0);
        assert_ne!(ui.selected_faces, vec![FaceKey::part(2, 9)], "the press toggled the face");
        // ... held: frames sync the scene but do not rebuild the pick scene for a held button.
        ui.snapshot.parts[0].color_rgba = [0.1, 0.2, 0.3, 1.0];
        scene.sync(&ui);
        scene.publish_pick_scene(false, &ui.section_view);
        assert!(crate::scene_sync::current_pick_scene().is_none(), "stale while the button is down");
        // The list opens with everything the ` key lists, and the press is undone.
        open_from_long_press(&mut scene, &mut ui, &rpc, &cam, before, centre());
        let entries = &ui.hover_list.as_ref().expect("list opens").entries;
        assert!(entries.len() > 1);
        assert_eq!(entries, &by_key);
        assert_eq!(ui.selected_faces, vec![FaceKey::part(2, 9)]);
        assert_eq!(ui.selected_part_ids, vec![2]);
    }

    #[test]
    fn sketch_mode_lists_the_sketch_entities_under_the_cursor() {
        let (mut ui, mut cam) = stacked_part_studio();
        let mut sketch = inventia_protocol::SketchData::new(50, "Sketch 1".into(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(5.0, 5.0), DVec2::new(15.0, 5.0), DVec2::new(5.0, 15.0)];
        sketch.curves = vec![
            inventia_math::SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            inventia_math::SketchCurve::Line { id: 2, start_idx: 0, end_idx: 2 },
        ];
        ui.active_sketch = Some(crate::sketch_session::ActiveSketchSession::new(sketch));
        press_grave(&mut ui, &mut cam, Some(centre()));
        let items: Vec<HoverItem> = ui.hover_list.as_ref().expect("list opens").entries.iter().map(|e| e.item.clone()).collect();
        assert!(items.contains(&HoverItem::SketchPoint(0)), "{items:?}");
        assert!(items.contains(&HoverItem::SketchCurve(1)) && items.contains(&HoverItem::SketchCurve(2)), "{items:?}");
        let rpc = RpcClientHandle::detached_for_test();
        click(&mut ui, &rpc, &mut cam, centre(), &HoverItem::SketchCurve(2));
        assert_eq!(ui.active_sketch.as_ref().unwrap().selected_curves, vec![2]);
    }
}
