#![forbid(unsafe_code)]
//! Drawing tabs: sheet and view edits of the active Drawing tab (every change is one
//! undo step + one commit) and view evaluation: each view is projected by the kernel
//! (exact hidden-line removal) and carries the driving sketch dimensions, with their tolerance
//! text, that are visible in it. Evaluations are cached per view until the view or its source
//! geometry changes; `ExportDrawing` writes the sheet as DXF or PDF.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use inventia_kernel::drawing::{EXACT_FACES, PlacedView, ProjectedView, ViewCurve, export_sheet_dxf, export_sheet_pdf, project_bodies, ViewBody};
use inventia_kernel::mesh_view::PlacedMesh;
use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind};
use inventia_math::{DVec2, DVec3, DimensionKind, SketchConstraint, SketchCurve};
use inventia_protocol::mate_anchor::{carry_edge_anchor, edge_point_anchors, find_edge_anchor};
use inventia_protocol::drawing::wrap_text;
use inventia_protocol::{
    AssemblyInstance, DrawingAnchor, DrawingAnnotation, DrawingAnnotationGeometry, DrawingAnnotationKind,
    DrawingMeasure, DrawingSnap, PartBody,
    DrawingCurve, DrawingDef, DrawingDimension, DrawingDimensionKind, DrawingExportFormat, DrawingSheet, DrawingView,
    DrawingViewDirection, DrawingViewGeometry, DrawingViewSource, FeatureId, FeatureNode, ServerResponse, SketchData,
    StudioTabId, StudioTabKind,
};

use crate::{ServerEngine, StudioTab};

impl ServerEngine {
    fn drawing_tab_idx(&self, tab_id: StudioTabId) -> Result<usize, ServerResponse> {
        self.tabs
            .iter()
            .position(|t| t.id == tab_id && t.drawing.is_some())
            .ok_or_else(|| ServerResponse::Error { message: "The active tab is not a Drawing tab".into() })
    }

    /// Applies `f` to the drawing of tab `idx` as one undo step / one mutation labelled `what`.
    fn edit_drawing(
        &mut self,
        idx: usize,
        what: String,
        connected_clients: u32,
        f: impl FnOnce(&mut DrawingDef),
    ) -> (ServerResponse, bool) {
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        f(tab.drawing.get_or_insert_with(DrawingDef::default));
        let (tab_id, tab_name) = (tab.id, tab.name.clone());
        self.record_mutation(format!("{tab_name} : {what}"));
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// [client] `ClientRequest::SetDrawingSheet`.
    pub(crate) fn handle_set_drawing_sheet(
        &mut self,
        tab_id: StudioTabId,
        sheet: DrawingSheet,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        if !sheet.is_valid() {
            return (ServerResponse::Error { message: "Invalid sheet size".into() }, false);
        }
        self.edit_drawing(idx, "Set Sheet".into(), connected_clients, |d| d.sheet = sheet)
    }

    /// [client] `ClientRequest::UpsertDrawingView`.
    pub(crate) fn handle_upsert_drawing_view(
        &mut self,
        tab_id: StudioTabId,
        mut view: DrawingView,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        if !view.is_valid() {
            return (ServerResponse::Error { message: "Invalid drawing view (scale must be positive)".into() }, false);
        }
        let (src_tab, want) = match view.source {
            DrawingViewSource::Part { tab_id, .. } => (tab_id, StudioTabKind::PartStudio),
            DrawingViewSource::Assembly { tab_id } => (tab_id, StudioTabKind::Assembly),
        };
        if !self.tabs.iter().any(|t| t.id == src_tab && t.kind() == want) {
            let what = if want == StudioTabKind::Assembly { "an Assembly" } else { "a Part Studio" };
            return (ServerResponse::Error { message: format!("View source tab #{src_tab} is not {what}") }, false);
        }
        if view.id == 0 {
            view.id = self.ids.next_id();
        } else {
            self.ids.observe(view.id);
        }
        let label = format!("Upsert View \"{}\"", view.name);
        self.edit_drawing(idx, label, connected_clients, |d| match d.views.iter_mut().find(|v| v.id == view.id) {
            Some(v) => *v = view,
            None => d.views.push(view),
        })
    }

    /// [client] `ClientRequest::DeleteDrawingView`.
    pub(crate) fn handle_delete_drawing_view(
        &mut self,
        tab_id: StudioTabId,
        view_id: u64,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        if !self.tabs[idx].drawing.as_ref().is_some_and(|d| d.views.iter().any(|v| v.id == view_id)) {
            return (ServerResponse::Error { message: format!("Drawing view #{view_id} not found") }, false);
        }
        self.edit_drawing(idx, format!("Delete View #{view_id}"), connected_clients, |d| {
            d.views.retain(|v| v.id != view_id);
            d.annotations.retain(|a| a.view_id() != Some(view_id));
        })
    }

    /// [client] `ClientRequest::UpsertDrawingAnnotation`.
    pub(crate) fn handle_upsert_drawing_annotation(
        &mut self,
        tab_id: StudioTabId,
        mut annotation: DrawingAnnotation,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        if let Err(message) = self.complete_annotation(idx, &mut annotation) {
            return (ServerResponse::Error { message }, false);
        }
        let what = match annotation.kind {
            DrawingAnnotationKind::CenterMark { .. } => "Center Mark",
            DrawingAnnotationKind::Centerline { .. } => "Centerline",
            DrawingAnnotationKind::LinearDimension { .. } | DrawingAnnotationKind::RadialDimension { .. } => "Dimension",
            DrawingAnnotationKind::Label { .. } => "Label",
        };
        let verb = if annotation.id == 0 { "Add" } else { "Edit" };
        if annotation.id == 0 {
            annotation.id = self.ids.next_id();
        } else {
            self.ids.observe(annotation.id);
        }
        self.edit_drawing(idx, format!("{verb} {what}"), connected_clients, |d| {
            match d.annotations.iter_mut().find(|a| a.id == annotation.id) {
                Some(a) => *a = annotation,
                None => d.annotations.push(annotation),
            }
        })
    }

    /// [client] `ClientRequest::DeleteDrawingAnnotation`.
    pub(crate) fn handle_delete_drawing_annotation(
        &mut self,
        tab_id: StudioTabId,
        annotation_id: u64,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        if !self.tabs[idx].drawing.as_ref().is_some_and(|d| d.annotations.iter().any(|a| a.id == annotation_id)) {
            return (ServerResponse::Error { message: format!("Drawing annotation #{annotation_id} not found") }, false);
        }
        self.edit_drawing(idx, "Delete Annotation".into(), connected_clients, |d| d.annotations.retain(|a| a.id != annotation_id))
    }

    /// Checks `annotation` against drawing tab `idx` and completes the anchors a client sent
    /// with only the picked edge point (see [`DrawingAnchor`]).
    fn complete_annotation(&self, idx: usize, annotation: &mut DrawingAnnotation) -> Result<(), String> {
        if let Some(p) = annotation.problem() {
            return Err(format!("Invalid annotation: {p}"));
        }
        let def = self.tabs[idx].drawing.as_ref().expect("drawing tab");
        let view = match annotation.view_id() {
            Some(id) => Some(def.views.iter().find(|v| v.id == id).ok_or_else(|| format!("Drawing view #{id} not found"))?),
            None => None,
        };
        let Some(view) = view else { return Ok(()) };
        for a in annotation.anchors_mut() {
            if a.anchor.signature.surface != 0 {
                continue;
            }
            let (part, _) = self.drawing_anchor_part(view, a.instance_id).ok_or("The annotated part is not in this view")?;
            a.anchor = edge_point_anchors(part)
                .into_iter()
                .find(|c| c.kind == a.anchor.kind && c.edge_id == a.anchor.edge_id && c.param[0] == a.anchor.param[0])
                .ok_or("The annotated edge no longer exists")?;
        }
        // A new annotation has to make sense in its view; an old one only reports its problem.
        if annotation.id == 0 {
            annotation_geometry(self, def, annotation, &mut EdgePoints::new()).map(|_| ())?;
        }
        Ok(())
    }

    /// The part an anchor of `view` is on, and the transform that places it.
    fn drawing_anchor_part(&self, view: &DrawingView, instance_id: Option<u64>) -> Option<(&PartBody, glam::DAffine3)> {
        let tab = self.tabs.iter().find(|t| t.id == view.source.tab_id())?;
        match (view.source, instance_id) {
            (DrawingViewSource::Part { part_id, .. }, None) => {
                Some((tab.parts.iter().find(|p| p.part_id == part_id)?, glam::DAffine3::IDENTITY))
            }
            (DrawingViewSource::Assembly { .. }, Some(id)) => {
                let inst = tab.assembly_instances.iter().find(|i| i.instance_id == id && i.visible)?;
                if inst.external_doc_path.is_some() || !inst.config_overrides.is_empty() {
                    return None;
                }
                let source = self.tabs.iter().find(|t| t.id == inst.source_tab_id && t.is_part_studio())?;
                let part = source.parts.iter().find(|p| p.part_id == inst.source_part_id)?;
                Some((part, instance_placement(inst)))
            }
            _ => None,
        }
    }

    /// Evaluated annotations of `def`, in order.
    pub(crate) fn drawing_annotations(&self, def: &DrawingDef) -> Vec<DrawingAnnotationGeometry> {
        let mut points = EdgePoints::new();
        def.annotations
            .iter()
            .map(|a| {
                annotation_geometry(self, def, a, &mut points).unwrap_or_else(|e| DrawingAnnotationGeometry {
                    id: a.id,
                    view_id: a.view_id(),
                    error: Some(e),
                    ..Default::default()
                })
            })
            .collect()
    }

    /// After Part Studio `tab_id` was rebuilt from `old_parts`: moves the annotations of every
    /// drawing view that shows its parts along with their edges. An anchor whose edge is gone
    /// stays as it is, and finds it again if it comes back (undo, the rollback bar).
    pub(crate) fn refresh_drawing_anchors(&mut self, tab_id: StudioTabId, old_parts: &[PartBody]) {
        let new_parts = &self.tabs[self.tab_index(tab_id)].parts;
        // The rebuilt part an anchor is on. Part ids repeat between tabs, so the tab counts.
        let part_of = |view: &DrawingView, instance_id: Option<u64>| {
            let part_id = match (view.source, instance_id) {
                (DrawingViewSource::Part { tab_id: t, part_id }, None) if t == tab_id => part_id,
                (DrawingViewSource::Assembly { tab_id: t }, Some(id)) => {
                    let instances = &self.tabs.iter().find(|x| x.id == t)?.assembly_instances;
                    instances.iter().find(|i| i.instance_id == id && i.source_tab_id == tab_id && i.external_doc_path.is_none())?.source_part_id
                }
                _ => return None,
            };
            new_parts.iter().find(|p| p.part_id == part_id)
        };
        let carry = |def: &mut DrawingDef| {
            let DrawingDef { views, annotations, .. } = def;
            for a in annotations {
                let Some(view) = views.iter().find(|v| Some(v.id) == a.view_id()) else { continue };
                for anchor in a.anchors_mut() {
                    let Some(part) = part_of(view, anchor.instance_id) else { continue };
                    // No old part (the document was just opened, or a rebuild had failed): nothing
                    // to compare with, and a guess could show a wrong dimension as a right one.
                    let Some(old) = old_parts.iter().find(|p| p.part_id == part.part_id) else { continue };
                    if let Some(fresh) = carry_edge_anchor(old, part, &anchor.anchor) {
                        anchor.anchor = fresh;
                    }
                }
            }
        };
        // Undo and redo steps too: they bring annotations back onto today's model.
        let mut updated = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate().filter(|(_, t)| t.drawing.is_some()) {
            let mut defs = (tab.drawing.clone(), Vec::new(), Vec::new());
            defs.0.iter_mut().for_each(carry);
            for (stack, out) in [(&tab.undo_stack, &mut defs.1), (&tab.redo_stack, &mut defs.2)] {
                out.extend(stack.iter().map(|s| s.drawing.clone()));
                out.iter_mut().flatten().for_each(carry);
            }
            updated.push((idx, defs));
        }
        for (idx, (drawing, undo, redo)) in updated {
            let tab = &mut self.tabs[idx];
            tab.drawing = drawing;
            tab.undo_stack.iter_mut().zip(undo).for_each(|(s, d)| s.drawing = d);
            tab.redo_stack.iter_mut().zip(redo).for_each(|(s, d)| s.drawing = d);
        }
    }
}

// ---- annotations -----------------------------------------------------------------------------

pub(crate) fn instance_placement(inst: &AssemblyInstance) -> glam::DAffine3 {
    let [rx, ry, rz] = inst.rotation_deg.map(f64::to_radians);
    glam::DAffine3::from_rotation_translation(
        glam::DQuat::from_euler(glam::EulerRot::XYZ, rx, ry, rz),
        DVec3::from_array(inst.translation_mm),
    )
}

/// How far (sheet mm) centre lines reach past the geometry.
const CENTER_OVERHANG_MM: f64 = 2.5;

/// Edge points per part (by its address), so a part with many annotations is measured once.
type EdgePoints = HashMap<usize, Vec<MateAnchor>>;

/// A resolved annotation point: view mm, the circle's radius and whether it faces the view.
struct AnchorPoint {
    pos: DVec2,
    radius: f64,
    facing: bool,
    lost: bool,
}

/// Draws `a` on the sheet. `Err`: there is nothing sensible to draw.
fn annotation_geometry(
    engine: &ServerEngine,
    def: &DrawingDef,
    a: &DrawingAnnotation,
    edge_points: &mut EdgePoints,
) -> Result<DrawingAnnotationGeometry, String> {
    let mut out = DrawingAnnotationGeometry { id: a.id, view_id: a.view_id(), ..Default::default() };
    let view = match a.view_id() {
        Some(id) => Some(def.views.iter().find(|v| v.id == id).ok_or("Its view no longer exists")?),
        None => None,
    };
    let mut point = |anchor: &DrawingAnchor| -> Result<AnchorPoint, String> {
        let view = view.expect("anchored annotations have a view");
        let (part, placement) = engine.drawing_anchor_part(view, anchor.instance_id).ok_or("The annotated part is not in this view")?;
        // `refresh_drawing_anchors` keeps the anchor on its edge: here it is there, or gone.
        let points = edge_points.entry(std::ptr::from_ref(part).addr()).or_insert_with(|| edge_point_anchors(part));
        let lost = find_edge_anchor(points, &anchor.anchor).is_none();
        let (frame, radius) = (anchor.anchor.fallback, anchor.anchor.signature.radius_mm);
        let (toward, x, y) = view_basis(view.direction);
        let p = placement.transform_point3(DVec3::from_array(frame.origin_local_mm));
        let axis = placement.transform_vector3(DVec3::from_array(anchor.anchor.signature.dir));
        Ok(AnchorPoint { pos: DVec2::from_array(to_view(p, x, y)), radius, facing: axis.dot(toward).abs() > 0.9999, lost })
    };
    let sheet = |p: DVec2| {
        let v = view.expect("anchored annotations have a view");
        (DVec2::from_array(v.position_mm) + p * v.scale).to_array()
    };
    let scale = view.map_or(1.0, |v| v.scale);
    let over = CENTER_OVERHANG_MM / scale;
    let mut lost = false;
    let dimension = |out: &mut DrawingAnnotationGeometry, d: &DrawingDimension| {
        out.lines.extend(dimension_lines(d).iter().filter_map(|c| match c {
            ViewCurve::Line { a, b } => Some([sheet(*a), sheet(*b)]),
            _ => None,
        }));
        out.arrows.extend(dimension_arrows(d).map(|[tip, from]| [sheet(tip), sheet(from)]));
        let at = sheet(DVec2::from_array(d.label_pos));
        out.text = Some(([at[0], at[1] + 0.8], d.text.clone()));
    };
    let flat_only = |what: &str| match view.map(|v| v.direction) {
        Some(DrawingViewDirection::Iso) => Err(format!("{what} need a Front, Top or Right view")),
        _ => Ok(()),
    };
    match &a.kind {
        DrawingAnnotationKind::CenterMark { at, .. } => {
            let c = point(at)?;
            lost |= c.lost;
            let r = if c.facing { c.radius } else { 0.0 } + over;
            for d in [DVec2::X, DVec2::Y] {
                out.center_lines.push([sheet(c.pos - d * r), sheet(c.pos + d * r)]);
            }
        }
        DrawingAnnotationKind::Centerline { a, b, .. } => {
            let (a, b) = (point(a)?, point(b)?);
            lost |= a.lost || b.lost;
            let d = (b.pos - a.pos).try_normalize().ok_or("Both ends of the centerline are at the same place in this view")?;
            out.center_lines.push([sheet(a.pos - d * over), sheet(b.pos + d * over)]);
        }
        DrawingAnnotationKind::LinearDimension { a, b, measure, label_pos, .. } => {
            flat_only("Dimensions")?;
            let (a, b) = (point(a)?, point(b)?);
            lost |= a.lost || b.lost;
            let d = b.pos - a.pos;
            let dir = match measure {
                DrawingMeasure::Aligned => d.normalize_or_zero(),
                DrawingMeasure::Horizontal => DVec2::X,
                DrawingMeasure::Vertical => DVec2::Y,
            };
            let value = d.dot(dir).abs();
            if value < 1e-6 {
                return Err("The two points have no distance to measure in this view".into());
            }
            dimension(&mut out, &DrawingDimension {
                sketch_id: 0,
                dimension_id: 0,
                kind: DrawingDimensionKind::Linear,
                a: a.pos.to_array(),
                b: b.pos.to_array(),
                direction: dir.to_array(),
                label_pos: *label_pos,
                value,
                text: dimension_text(DrawingDimensionKind::Linear, value),
                tolerance: None,
            });
        }
        DrawingAnnotationKind::RadialDimension { at, diameter, label_pos, .. } => {
            let c = point(at)?;
            lost |= c.lost;
            if !c.facing || c.radius <= 0.0 {
                return Err("A diameter or radius needs a circle that faces the view".into());
            }
            let d = (DVec2::from_array(*label_pos) - c.pos).try_normalize().unwrap_or(DVec2::X) * c.radius;
            let (kind, start, value) =
                if *diameter { (DrawingDimensionKind::Diameter, c.pos - d, 2.0 * c.radius) } else { (DrawingDimensionKind::Radius, c.pos, c.radius) };
            dimension(&mut out, &DrawingDimension {
                sketch_id: 0,
                dimension_id: 0,
                kind,
                a: start.to_array(),
                b: (c.pos + d).to_array(),
                direction: [0.0; 2],
                label_pos: *label_pos,
                value,
                text: dimension_text(kind, value),
                tolerance: None,
            });
        }
        DrawingAnnotationKind::Label { text, position_mm, leader } => {
            let mut at = *position_mm;
            if let Some((_, anchor)) = leader {
                let p = point(anchor)?;
                lost |= p.lost;
                let tip = sheet(p.pos);
                at = [tip[0] + at[0], tip[1] + at[1]];
                // From just under (or over) the text, whichever side faces the point.
                let foot = [at[0], if tip[1] <= at[1] { at[1] - 1.0 } else { at[1] + inventia_kernel::drawing::SHEET_TEXT_HEIGHT_MM + 1.0 }];
                out.lines.push([foot, tip]);
                out.arrows.push([tip, foot]);
                out.text = Some((at, text.trim().to_string()));
            } else {
                // Free text starts where it was put and stays on the paper.
                let room = def.sheet.dimensions_mm()[0] - inventia_kernel::drawing::SHEET_BORDER_MM - at[0];
                out.text = Some((at, wrap_text(text, room.max(40.0))));
                out.left = true;
            }
        }
    }
    if lost {
        out.error = Some("The edge it was attached to no longer exists".into());
    }
    Ok(out)
}

/// Arrow heads of a dimension (view mm): tip and a point the arrow comes from.
fn dimension_arrows(d: &DrawingDimension) -> impl Iterator<Item = [DVec2; 2]> + use<> {
    let (a, b, label) = (DVec2::from_array(d.a), DVec2::from_array(d.b), DVec2::from_array(d.label_pos));
    let list = match d.kind {
        DrawingDimensionKind::Linear => {
            let n = DVec2::from_array(d.direction).perp();
            let (pa, pb) = (a + n * (label - a).dot(n), b + n * (label - b).dot(n));
            vec![[pa, pb], [pb, pa]]
        }
        DrawingDimensionKind::Diameter => vec![[a, b], [b, a]],
        DrawingDimensionKind::Radius => vec![[b, a]],
        DrawingDimensionKind::Angle => Vec::new(),
    };
    list.into_iter()
}

/// The points of the parts in a view that annotations can attach to. Points at the same place
/// in the view are listed once (circles of different size are different points).
fn view_snaps(engine: &ServerEngine, view: &DrawingView) -> Vec<DrawingSnap> {
    let instances: Vec<Option<u64>> = match view.source {
        DrawingViewSource::Part { .. } => vec![None],
        DrawingViewSource::Assembly { tab_id } => engine
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.assembly_instances.iter().map(|i| Some(i.instance_id)).collect())
            .unwrap_or_default(),
    };
    let (toward, x, y) = view_basis(view.direction);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for instance_id in instances {
        let Some((part, placement)) = engine.drawing_anchor_part(view, instance_id) else { continue };
        let project = |p: [f64; 3]| to_view(placement.transform_point3(DVec3::from_array(p)), x, y);
        let anchors = edge_point_anchors(part);
        let mut edge_ends: HashMap<u32, Vec<[f64; 2]>> = HashMap::new();
        for a in anchors.iter().filter(|a| a.kind == MateAnchorKind::EdgeEndpoint) {
            edge_ends.entry(a.edge_id).or_default().push(project(a.fallback.origin_local_mm));
        }
        let ends_of = |edge_id| edge_ends.get(&edge_id).and_then(|e| <[[f64; 2]; 2]>::try_from(e.as_slice()).ok());
        for a in &anchors {
            let axis = placement.transform_vector3(DVec3::from_array(a.signature.dir));
            let pos = project(a.fallback.origin_local_mm);
            let (circle, ends) = match a.kind {
                MateAnchorKind::CircularEdgeCenter if axis.dot(toward).abs() > 0.9999 => {
                    (Some((a.signature.radius_mm, ends_of(a.edge_id).is_none())), None)
                }
                MateAnchorKind::EdgeMidpoint if a.signature.radius_mm == 0.0 => (None, ends_of(a.edge_id)),
                _ => (None, None),
            };
            let q = |v: f64| (v * 1e4).round() as i64;
            let radius = circle.map_or(-1, |c| q(c.0));
            let length = ends.map_or(0, |[a, b]| q((a[0] - b[0]).hypot(a[1] - b[1])));
            if seen.insert((a.kind as u8, q(pos[0]), q(pos[1]), radius, length)) {
                out.push(DrawingSnap { instance_id, edge_id: a.edge_id, kind: a.kind, end: a.param[0] as u8, pos, circle, ends });
            }
        }
    }
    out
}

// ---- view evaluation -----------------------------------------------------------------

/// One evaluated view: the kernel projection (kept for export) and its wire form.
pub(crate) struct EvaluatedView {
    projection: Option<Arc<ProjectedView>>,
    pub(crate) geometry: DrawingViewGeometry,
}

/// View axes in world space: `(toward_viewer, x, y)` with `x = up x toward`, `y = up`.
fn view_basis(direction: DrawingViewDirection) -> (DVec3, DVec3, DVec3) {
    let (t, u) = direction.view_axes();
    let (t, u) = (DVec3::from_array(t), DVec3::from_array(u));
    (t, u.cross(t), u)
}

fn to_view(p: DVec3, x: DVec3, y: DVec3) -> [f64; 2] {
    [p.dot(x), p.dot(y)]
}

fn curve_to_wire(c: &ViewCurve) -> DrawingCurve {
    match c {
        ViewCurve::Line { a, b } => DrawingCurve::Line { a: a.to_array(), b: b.to_array() },
        ViewCurve::Circle { center, radius } => DrawingCurve::Circle { center: center.to_array(), radius: *radius },
        ViewCurve::Arc { center, radius, start_rad, end_rad } => {
            DrawingCurve::Arc { center: center.to_array(), radius: *radius, start_rad: *start_rad, end_rad: *end_rad }
        }
        ViewCurve::Polyline(pts) => DrawingCurve::Polyline(pts.iter().map(|p| p.to_array()).collect()),
    }
}

/// Dimension text without tolerance: `20`, `12.5`, `\u{d8}10`, `R5`, `30\u{b0}`.
fn dimension_text(kind: DrawingDimensionKind, value: f64) -> String {
    let v = if (value - value.round()).abs() < 1e-6 {
        format!("{}", value.round())
    } else {
        let s = format!("{value:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    match kind {
        DrawingDimensionKind::Linear => v,
        DrawingDimensionKind::Diameter => format!("\u{d8}{v}"),
        DrawingDimensionKind::Radius => format!("R{v}"),
        DrawingDimensionKind::Angle => format!("{v}\u{b0}"),
    }
}

/// Sketches that build geometry (profiles / paths / revolve axes of solid features).
fn consumed_sketches(features: &[FeatureNode]) -> HashSet<FeatureId> {
    features.iter().flat_map(FeatureNode::used_sketches).collect()
}

/// 3D geometry of one sketch dimension.
struct Dim3 {
    kind: DrawingDimensionKind,
    a: DVec3,
    b: DVec3,
    /// Linear: unit measuring direction; otherwise zero.
    dir: DVec3,
    label: DVec3,
    /// Points that must lie on the viewed part.
    anchors: Vec<DVec3>,
}

/// None when the dimension's entities are missing.
fn sketch_dimension_3d(sk: &SketchData, kind: &DimensionKind, label_uv: DVec2) -> Option<Dim3> {
    let frame = sk.plane.frame();
    let w = |p: DVec2| frame.to_world(p);
    let pt = |i: usize| sk.points.get(i).copied();
    let curve = |id: u32| sk.curves.iter().find(|c| c.id() == id);
    let line = |id: u32| match curve(id)? {
        SketchCurve::Line { start_idx, end_idx, .. } => Some((pt(*start_idx)?, pt(*end_idx)?)),
        _ => None,
    };
    let circle = |id: u32| {
        let c = curve(id)?;
        Some((pt(c.center_idx()?)?, c.radius(&sk.points)?))
    };
    let foot = |p: DVec2, (a, b): (DVec2, DVec2)| {
        let d = b - a;
        let l2 = d.length_squared();
        if l2 < 1e-24 { a } else { a + d * ((p - a).dot(d) / l2) }
    };
    // Linear dimension between uv points `a`, `b` measured along uv `dir`.
    let linear = |a: DVec2, b: DVec2, dir: DVec2, anchors: Vec<DVec2>| -> Option<Dim3> {
        let d = (frame.u_axis * dir.x + frame.v_axis * dir.y).normalize_or_zero();
        (d != DVec3::ZERO).then(|| Dim3 {
            kind: DrawingDimensionKind::Linear,
            a: w(a),
            b: w(b),
            dir: d,
            label: w(label_uv),
            anchors: anchors.into_iter().map(w).collect(),
        })
    };
    // Circle anchor: 0 = center, 1 = near side (toward `toward`), 2 = far side.
    let circle_point = |c: DVec2, r: f64, toward: DVec2, anchor: u8| -> DVec2 {
        let d = (toward - c).normalize_or_zero();
        match anchor {
            1 => c + d * r,
            2 => c - d * r,
            _ => c,
        }
    };
    match *kind {
        DimensionKind::Horizontal { p0, p1 } => {
            let (a, b) = (pt(p0)?, pt(p1)?);
            linear(a, b, DVec2::X, vec![a, b])
        }
        DimensionKind::Vertical { p0, p1 } => {
            let (a, b) = (pt(p0)?, pt(p1)?);
            linear(a, b, DVec2::Y, vec![a, b])
        }
        DimensionKind::Direct { p0, p1 } => {
            let (a, b) = (pt(p0)?, pt(p1)?);
            linear(a, b, (b - a).normalize_or_zero(), vec![a, b])
        }
        DimensionKind::LineLineDistance { line_a, line_b } => {
            let la = line(line_a)?;
            let lb = line(line_b)?;
            let a = (la.0 + la.1) * 0.5;
            let b = foot(a, lb);
            linear(a, b, (lb.1 - lb.0).perp().normalize_or_zero(), vec![la.0, la.1, lb.0, lb.1])
        }
        DimensionKind::LinePointDistance { line_id, pt_idx } => {
            let l = line(line_id)?;
            let b = pt(pt_idx)?;
            let a = foot(b, l);
            linear(a, b, (l.1 - l.0).perp().normalize_or_zero(), vec![l.0, l.1, b])
        }
        DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
            let (c, r) = circle(circle_id)?;
            let l = line(line_id)?;
            let a = foot(c, l);
            let b = circle_point(c, r, a, circle_anchor);
            linear(a, b, (l.1 - l.0).perp().normalize_or_zero(), vec![l.0, l.1, c])
        }
        DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
            let (c, r) = circle(circle_id)?;
            let a = pt(pt_idx)?;
            let b = circle_point(c, r, a, circle_anchor);
            linear(a, b, (b - a).normalize_or_zero(), vec![a, c])
        }
        DimensionKind::CircleCircleDistance { circle_a, circle_b, anchor_a, anchor_b } => {
            let (ca, ra) = circle(circle_a)?;
            let (cb, rb) = circle(circle_b)?;
            let a = circle_point(ca, ra, cb, anchor_a);
            let b = circle_point(cb, rb, ca, anchor_b);
            linear(a, b, (cb - ca).normalize_or_zero(), vec![ca, cb])
        }
        DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
            let (c, r) = circle(curve_id)?;
            let mut d = (label_uv - c).normalize_or_zero();
            if d == DVec2::ZERO {
                d = DVec2::X;
            }
            let diameter = matches!(kind, DimensionKind::Diameter { .. });
            Some(Dim3 {
                kind: if diameter { DrawingDimensionKind::Diameter } else { DrawingDimensionKind::Radius },
                a: w(if diameter { c - d * r } else { c }),
                b: w(c + d * r),
                dir: DVec3::ZERO,
                label: w(label_uv),
                anchors: vec![w(c)],
            })
        }
        DimensionKind::Angle { line_a, line_b } => {
            let la = line(line_a)?;
            let lb = line(line_b)?;
            Some(Dim3 {
                kind: DrawingDimensionKind::Angle,
                a: w((la.0 + la.1) * 0.5),
                b: w((lb.0 + lb.1) * 0.5),
                dir: DVec3::ZERO,
                label: w(label_uv),
                anchors: vec![w(la.0), w(la.1), w(lb.0), w(lb.1)],
            })
        }
    }
}

/// Driving dimensions of the geometry sketches of Part Studio `tab` that are visible in a view
/// in `direction`: linear ones measured in the view plane, radial / angular ones whose sketch
/// plane faces the view; with `bounds`, only those whose points lie on that part.
fn view_dimensions(tab: &StudioTab, bounds: Option<(DVec3, DVec3)>, direction: DrawingViewDirection) -> Vec<DrawingDimension> {
    const PARALLEL_TOL: f64 = 1e-4;
    let (toward, x, y) = view_basis(direction);
    let consumed = consumed_sketches(&tab.features);
    let mut out = Vec::new();
    for f in &tab.features {
        let FeatureNode::Sketch(stored) = f else { continue };
        if !consumed.contains(&stored.id) {
            continue;
        }
        // The kernel's evaluated copy (expressions applied, references re-projected).
        let sk = tab.kernel.cached_sketches.get(&stored.id).unwrap_or(stored);
        let facing = sk.plane.frame().normal.dot(toward).abs() > 1.0 - PARALLEL_TOL;
        for c in &sk.constraints {
            let SketchConstraint::Dimension { id, kind, value_mm, label_pos_uv, driven, tolerance, .. } = c else { continue };
            if *driven {
                continue;
            }
            let Some(d) = sketch_dimension_3d(sk, kind, *label_pos_uv) else { continue };
            let visible = match d.kind {
                DrawingDimensionKind::Linear => d.dir.dot(toward).abs() < PARALLEL_TOL,
                _ => facing,
            };
            if !visible {
                continue;
            }
            if let Some((lo, hi)) = bounds {
                let tol = DVec3::splat(1e-3 * (hi - lo).length() + 1e-3);
                if !d.anchors.iter().all(|p| p.cmpge(lo - tol).all() && p.cmple(hi + tol).all()) {
                    continue;
                }
            }
            let dir2 = DVec2::new(d.dir.dot(x), d.dir.dot(y)).normalize_or_zero();
            out.push(DrawingDimension {
                sketch_id: sk.id,
                dimension_id: *id,
                kind: d.kind,
                a: to_view(d.a, x, y),
                b: to_view(d.b, x, y),
                direction: dir2.to_array(),
                label_pos: to_view(d.label, x, y),
                value: *value_mm,
                text: dimension_text(d.kind, *value_mm),
                tolerance: tolerance.as_ref().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            });
        }
    }
    out
}

/// Rotation of an assembly instance (`XYZ` Euler degrees, as `assembly.rs` `Iso::of_instance`)
/// as the kernel's `OcctShape::transform` angles (`Rz * Ry * Rx`, radians).
pub(crate) fn instance_rotation_rad(rotation_deg: [f64; 3]) -> DVec3 {
    let [rx, ry, rz] = rotation_deg.map(f64::to_radians);
    let m = glam::DMat3::from_euler(glam::EulerRot::XYZ, rx, ry, rz);
    // Decompose m = Rz(c) Ry(b) Rx(a); entry (row, col) = m.col(col)[row].
    let r = |row: usize, col: usize| m.col(col)[row];
    let b = (-r(2, 0)).clamp(-1.0, 1.0).asin();
    if b.cos().abs() > 1e-9 {
        DVec3::new(r(2, 1).atan2(r(2, 2)), b, r(1, 0).atan2(r(0, 0)))
    } else {
        DVec3::new(0.0, b, (-r(0, 1)).atan2(r(1, 1)))
    }
}

/// Extension + dimension lines of a dimension (view mm) for the sheet export.
fn dimension_lines(d: &DrawingDimension) -> Vec<ViewCurve> {
    let (a, b, label) = (DVec2::from_array(d.a), DVec2::from_array(d.b), DVec2::from_array(d.label_pos));
    let line = |a: DVec2, b: DVec2| ViewCurve::Line { a, b };
    match d.kind {
        DrawingDimensionKind::Linear => {
            // The dimension line runs along `direction` through the label.
            let n = DVec2::from_array(d.direction).perp();
            let (pa, pb) = (a + n * (label - a).dot(n), b + n * (label - b).dot(n));
            vec![line(a, pa), line(b, pb), line(pa, pb)]
        }
        DrawingDimensionKind::Diameter | DrawingDimensionKind::Radius => vec![line(a, b), line(b, label)],
        DrawingDimensionKind::Angle => vec![line(a, label), line(b, label)],
    }
}

impl ServerEngine {
    /// Cache key of a view: its definition and the geometry revisions of everything it shows.
    fn drawing_view_key(&self, view: &DrawingView) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Not its name, scale or place: those move the picture, they do not change it.
        format!("{:?} {:?}", view.source, view.direction).hash(&mut h);
        if let Some(t) = self.tabs.iter().find(|t| t.id == view.source.tab_id()) {
            t.geometry_rev.hash(&mut h);
            if t.is_assembly {
                for i in &t.assembly_instances {
                    format!("{i:?}").hash(&mut h);
                    if let Some(s) = self.tabs.iter().find(|s| s.id == i.source_tab_id) {
                        s.geometry_rev.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    /// The exact shape of an instance where it stands. `None` for linked, configured or derived
    /// parts: only their meshes are known.
    pub(crate) fn placed_shape(&self, inst: &AssemblyInstance) -> Option<inventia_kernel::occt_ffi::OcctShape> {
        self.source_shape(inst)?.transform(DVec3::from_array(inst.translation_mm), instance_rotation_rad(inst.rotation_deg)).ok()
    }

    /// The exact shape an instance shows, as its Part Studio has it.
    pub(crate) fn source_shape(&self, inst: &AssemblyInstance) -> Option<&inventia_kernel::occt_ffi::OcctShape> {
        if inst.external_doc_path.is_some() || !inst.config_overrides.is_empty() {
            return None;
        }
        let tab = self.tabs.iter().find(|t| t.id == inst.source_tab_id && t.is_part_studio())?;
        tab.kernel.cached_bodies.iter().find(|b| b.0 == inst.source_part_id).map(|b| &b.3)
    }

    fn evaluate_drawing_view(&self, view: &DrawingView) -> EvaluatedView {
        let mut geometry = DrawingViewGeometry { view_id: view.id, ..Default::default() };
        let fail = |mut g: DrawingViewGeometry, e: String| {
            g.error = Some(e);
            EvaluatedView { projection: None, geometry: g }
        };
        let projected = match view.source {
            DrawingViewSource::Part { tab_id, part_id } => {
                let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id && t.is_part_studio()) else {
                    return fail(geometry, format!("Part Studio #{tab_id} no longer exists"));
                };
                let Some(part) = tab.parts.iter().find(|p| p.part_id == part_id) else {
                    return fail(geometry, format!("Part #{part_id} no longer exists in \"{}\"", tab.name));
                };
                let bounds = part.mesh.bounds.map(|b| (b.min.as_dvec3(), b.max.as_dvec3()));
                geometry.dimensions = view_dimensions(tab, bounds, view.direction);
                let shape = tab.kernel.cached_bodies.iter().find(|b| b.0 == part_id).map(|b| b.3.clone());
                let mesh = PlacedMesh { mesh: &part.mesh, rotation: glam::DQuat::IDENTITY, translation: DVec3::ZERO };
                project_bodies(&[ViewBody { mesh, shape }], view.direction)
            }
            DrawingViewSource::Assembly { tab_id } => {
                let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id && t.is_assembly) else {
                    return fail(geometry, format!("Assembly #{tab_id} no longer exists"));
                };
                let visible: Vec<(&AssemblyInstance, Arc<Vec<PartBody>>)> = tab
                    .assembly_instances
                    .iter()
                    .filter(|i| i.visible)
                    .map(|i| (i, self.evaluate_source_parts_cached(i.external_doc_path.as_deref(), i.source_tab_id, &i.config_overrides)))
                    .collect();
                let found: Vec<(&AssemblyInstance, &PartBody)> =
                    visible.iter().filter_map(|(i, parts)| parts.iter().find(|p| p.part_id == i.source_part_id).map(|p| (*i, p))).collect();
                if found.len() < visible.len() {
                    geometry.error = Some(format!("{} instance(s) not shown: their part is missing", visible.len() - found.len()));
                }
                let exact = found.iter().map(|(_, p)| p.mesh.faces.len()).sum::<usize>() <= EXACT_FACES;
                let bodies: Vec<ViewBody> = found
                    .iter()
                    .map(|(i, p)| {
                        let (_, rotation, translation) = instance_placement(i).to_scale_rotation_translation();
                        ViewBody { mesh: PlacedMesh { mesh: &p.mesh, rotation, translation }, shape: if exact { self.placed_shape(i) } else { None } }
                    })
                    .collect();
                project_bodies(&bodies, view.direction)
            }
        };
        match projected {
            Ok(p) => {
                geometry.visible = p.visible.iter().map(curve_to_wire).collect();
                geometry.hidden = p.hidden.iter().map(curve_to_wire).collect();
                geometry.snaps = view_snaps(self, view);
                EvaluatedView { projection: Some(Arc::new(p)), geometry }
            }
            Err(e) => fail(geometry, format!("Projection failed: {e}")),
        }
    }

    /// Evaluated views of Drawing tab `tab`, in `views` order (cached until the view or its
    /// source geometry changes).
    pub(crate) fn drawing_views(&self, tab: &StudioTab) -> Vec<Arc<EvaluatedView>> {
        let Some(def) = tab.drawing.as_ref().filter(|_| !self.outline_only) else { return Vec::new() };
        let lock = || self.drawing_cache.lock().unwrap_or_else(|p| p.into_inner());
        let same = |key: u64| lock().values().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
        let mut out = Vec::with_capacity(def.views.len());
        for view in &def.views {
            let key = self.drawing_view_key(view);
            let hit = lock().get(&view.id).filter(|(k, _)| *k == key).map(|(_, v)| v.clone());
            let ev = match hit {
                Some(v) => v,
                // Another view of the same.
                None if let Some(v) = same(key) => {
                    let geometry = DrawingViewGeometry { view_id: view.id, ..v.geometry.clone() };
                    let v = Arc::new(EvaluatedView { projection: v.projection.clone(), geometry });
                    lock().insert(view.id, (key, v.clone()));
                    v
                }
                None => {
                    inventia_kernel::work::report(&format!("Drawing view \"{}\"", view.name));
                    let t0 = std::time::Instant::now();
                    let v = Arc::new(self.evaluate_drawing_view(view));
                    log::info!("Drawing view {} projected in {} ms ({} curves)", view.id, t0.elapsed().as_millis(), v.geometry.visible.len() + v.geometry.hidden.len());
                    if !inventia_kernel::work::is_cancelled() {
                        lock().insert(view.id, (key, v.clone()));
                    }
                    v
                }
            };
            out.push(ev);
        }
        out
    }

    /// [client] `ClientRequest::ExportDrawing`: the sheet with every view's curves plus the
    /// extension / dimension lines of its dimensions, plus the view names and the dimension
    /// value + tolerance texts (`PlacedView::with_dimensions`).
    pub(crate) fn handle_export_drawing(&self, tab_id: StudioTabId, path: String, format: DrawingExportFormat) -> (ServerResponse, bool) {
        let idx = match self.drawing_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return (e, false),
        };
        let tab = &self.tabs[idx];
        let def = tab.drawing.as_ref().expect("drawing tab");
        let mut placed = Vec::new();
        for (view, ev) in def.views.iter().zip(self.drawing_views(tab)) {
            let Some(p) = &ev.projection else { continue };
            let mut projection = ProjectedView::clone(p);
            projection.visible.extend(ev.geometry.dimensions.iter().flat_map(dimension_lines));
            placed.push(PlacedView::new(view, projection).with_dimensions(&ev.geometry.dimensions));
        }
        let mut marks = self.drawing_annotations(def);
        // The arrow heads of the views' own (sketch) dimensions.
        for (view, ev) in def.views.iter().zip(self.drawing_views(tab)) {
            let sheet = |p: DVec2| (DVec2::from_array(view.position_mm) + p * view.scale).to_array();
            let arrows = ev.geometry.dimensions.iter().flat_map(dimension_arrows).map(|[a, b]| [sheet(a), sheet(b)]).collect();
            marks.push(DrawingAnnotationGeometry { arrows, ..Default::default() });
        }
        let res = match format {
            DrawingExportFormat::Dxf => export_sheet_dxf(Path::new(&path), &def.sheet, &placed, &marks),
            DrawingExportFormat::Pdf => export_sheet_pdf(Path::new(&path), &def.sheet, &placed, &marks),
        };
        match res {
            Ok(bytes_written) => (ServerResponse::StepExported { path, bytes_written }, false),
            Err(e) => (ServerResponse::Error { message: format!("Drawing export failed: {e}") }, false),
        }
    }
}
