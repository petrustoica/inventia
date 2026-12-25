//! One dialog for holes, lofts, surfaces, sheet metal, frames, shells, moved parts and patterns. The feature being made is the
//! state: its selection boxes, their contents and what a click does are read from and written to
//! it, so new features and edits, preview and result are the same thing.

use egui::{DragValue, RichText};
use inventia_math::{DVec3, DatumPlane, PlaneFrame3};
use inventia_protocol::{
    BodyData, BodyOp, ClientRequest, CurveSet, CutKeep, CutTool, EdgeRef, ExtrudeMode, FRAME_PROFILES, FaceRef, FaceSurfaceKind, FeatureId, FeatureNode, FrameCorner, FrameData,
    FrameProfile, HoleData, HoleDepth, HoleFit, HolePlacement, HoleStyle, LoftData, LoftSection, PartId, RegionRef, RevolveAxis, SCREW_SIZES, ScrewSize,
    SheetMetalData, SheetMetalOp, SheetParams, SketchPlaneRef, SurfaceData, SurfaceOp,
};

use crate::feature_dialogs::selection_box;
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement;
use inventia_client_core::rpc::RpcClientHandle;

pub struct ModellingDialog {
    pub feature: FeatureNode,
    /// The selection box that viewport clicks go to.
    pub slot: usize,
}

/// What a tool button makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Hole,
    Loft,
    SurfaceExtrude,
    SurfaceRevolve,
    SurfaceSweep,
    Fill,
    Offset,
    Split,
    Thicken,
    Sew,
    SheetBase,
    Contour,
    Flange,
    FlatPattern,
    Frame,
    Shell,
    MovePart,
    CopyPart,
    DeletePart,
    LinearPattern,
    CircularPattern,
}

/// Everything under the cursor when the user clicks.
#[derive(Clone, Debug, Default)]
pub struct Pick {
    pub region: Option<RegionRef>,
    pub face: Option<FaceRef>,
    /// Where the face was hit.
    pub at_mm: Option<DVec3>,
    pub edge: Option<EdgeRef>,
    pub curve: Option<(FeatureId, u32)>,
    pub point: Option<(FeatureId, usize)>,
    pub part: Option<PartId>,
    pub plane: Option<SketchPlaneRef>,
    /// Of the straight edge or round face under the cursor.
    pub axis: Option<RevolveAxis>,
    /// A feature that adds or cuts material (clicked in the tree).
    pub feature: Option<FeatureId>,
    /// Shift: the whole sketch of `curve`.
    pub whole: bool,
}

/// What a selection box takes; the viewport lights up nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wants {
    pub region: bool,
    pub face: bool,
    pub edge: bool,
    pub curve: bool,
    pub point: bool,
    pub part: bool,
    pub plane: bool,
    /// Lines, straight edges and round faces as a direction or axis.
    pub axis: bool,
    pub feature: bool,
}

const NOTHING: Wants = Wants { region: false, face: false, edge: false, curve: false, point: false, part: false, plane: false, axis: false, feature: false };
const CURVES: Wants = Wants { edge: true, curve: true, ..NOTHING };
const PARTS: Wants = Wants { part: true, ..NOTHING };
const AXIS: Wants = Wants { edge: true, curve: true, face: true, axis: true, ..NOTHING };

/// One selection box of a feature.
struct Slot {
    title: &'static str,
    hint: &'static str,
    wants: Wants,
}

fn curve_set() -> CurveSet {
    CurveSet::default()
}

impl Kind {
    pub fn new_feature(self, features: &[FeatureNode]) -> FeatureNode {
        let mode = ExtrudeMode::New;
        let surface = |op: SurfaceOp| FeatureNode::Surface(SurfaceData { id: 0, name: FeatureNode::new_name(features, op.label()), op });
        let sheet = |op: SheetMetalOp| FeatureNode::SheetMetal(SheetMetalData { id: 0, name: FeatureNode::new_name(features, op.label()), op });
        // New sheets start like the last one: a part is made of one material.
        let params = features
            .iter()
            .rev()
            .find_map(|f| match f {
                FeatureNode::SheetMetal(SheetMetalData { op: SheetMetalOp::Base { params, .. } | SheetMetalOp::Contour { params, .. }, .. }) => Some(*params),
                _ => None,
            })
            .unwrap_or_default();
        let body = |op: BodyOp| FeatureNode::Body(BodyData { id: 0, name: FeatureNode::new_name(features, op.label()), op });
        let shift = |copy| BodyOp::Move { parts: Vec::new(), by_mm: [0.0; 3], axis: RevolveAxis::WorldZ, angle_deg: 0.0, copy };
        match self {
            Kind::Shell => body(BodyOp::Shell { part_id: 0, faces: Vec::new(), thickness_mm: 2.0, outside: false }),
            Kind::MovePart => body(shift(false)),
            Kind::CopyPart => body(shift(true)),
            Kind::DeletePart => body(BodyOp::Delete { parts: Vec::new() }),
            Kind::LinearPattern => body(BodyOp::Linear {
                parts: Vec::new(), features: Vec::new(), join: false, axis: RevolveAxis::WorldX, spacing_mm: 20.0, count: 3, axis2: None, spacing2_mm: 20.0, count2: 2,
            }),
            Kind::CircularPattern => {
                body(BodyOp::Circular { parts: Vec::new(), features: Vec::new(), join: false, axis: RevolveAxis::WorldZ, angle_deg: 360.0, count: 6 })
            }
            Kind::Hole => FeatureNode::Hole(HoleData {
                id: 0,
                name: FeatureNode::new_name(features, "Hole"),
                placement: HolePlacement::Plane { plane: SketchPlaneRef::Datum(DatumPlane::Top), at_mm: Vec::new() },
                diameter_mm: SCREW_SIZES[5].normal_mm,
                depth: HoleDepth::Through,
                style: HoleStyle::Plain,
                thread: None,
                flip: false,
                target_parts: Vec::new(),
                merge_all: true,
            }),
            Kind::Loft => FeatureNode::Loft(LoftData {
                id: 0,
                name: FeatureNode::new_name(features, "Loft"),
                sections: Vec::new(),
                ruled: false,
                surface: false,
                mode,
                target_parts: Vec::new(),
                merge_all: true,
            }),
            Kind::SurfaceExtrude => surface(SurfaceOp::Extrude { curves: curve_set(), depth_mm: 20.0, symmetric: false }),
            Kind::SurfaceRevolve => surface(SurfaceOp::Revolve { curves: curve_set(), axis: RevolveAxis::WorldZ, angle_deg: 360.0, symmetric: false }),
            Kind::SurfaceSweep => surface(SurfaceOp::Sweep { curves: curve_set(), path: curve_set() }),
            Kind::Fill => surface(SurfaceOp::Fill { curves: curve_set() }),
            Kind::Offset => surface(SurfaceOp::Offset { faces: Vec::new(), distance_mm: 0.0 }),
            Kind::Split => surface(SurfaceOp::Cut { targets: Vec::new(), tool: CutTool::Plane(SketchPlaneRef::Datum(DatumPlane::Top)), keep: CutKeep::Both, keep_tool: false }),
            Kind::Thicken => surface(SurfaceOp::Thicken { part_id: 0, thickness_mm: 2.0, symmetric: false, mode, target_parts: Vec::new(), merge_all: true }),
            Kind::Sew => surface(SurfaceOp::Sew { parts: Vec::new(), tolerance_mm: 0.01 }),
            Kind::SheetBase => sheet(SheetMetalOp::Base { sketch_id: 0, selected_regions: Vec::new(), flip: false, params }),
            Kind::Contour => sheet(SheetMetalOp::Contour { sketch_id: 0, curve_ids: Vec::new(), width_mm: 50.0, symmetric: false, flip: false, params }),
            Kind::Flange => sheet(SheetMetalOp::Flange {
                edges: Vec::new(), length_mm: 20.0, angle_deg: 90.0, radius_mm: None, gap_start_mm: 0.0, gap_end_mm: 0.0, inside: false, flip: false,
            }),
            Kind::FlatPattern => sheet(SheetMetalOp::FlatPattern { part_id: 0, face: None, k_factor: None }),
            Kind::Frame => FeatureNode::Frame(FrameData {
                id: 0,
                name: FeatureNode::new_name(features, "Frame"),
                paths: Vec::new(),
                lines_mm: Vec::new(),
                profile: FRAME_PROFILES[4],
                rotation_deg: 0.0,
                corner: FrameCorner::Miter,
            }),
        }
    }
}

/// `(mode, merge with all, chosen parts)` of features that join or cut parts.
fn scope(f: &mut FeatureNode) -> Option<(Option<&mut ExtrudeMode>, &mut bool, &mut Vec<PartId>)> {
    match f {
        FeatureNode::Hole(h) => Some((None, &mut h.merge_all, &mut h.target_parts)),
        FeatureNode::Loft(l) if !l.surface => Some((Some(&mut l.mode), &mut l.merge_all, &mut l.target_parts)),
        FeatureNode::Surface(SurfaceData { op: SurfaceOp::Thicken { mode, target_parts, merge_all, .. }, .. }) => Some((Some(mode), merge_all, target_parts)),
        _ => None,
    }
}

fn slots(f: &FeatureNode) -> Vec<Slot> {
    let slot = |title, hint, wants| Slot { title, hint, wants };
    match f {
        FeatureNode::Hole(_) => vec![slot(
            "Positions",
            "Click a flat face where a hole goes, a sketch point, or a sketch circle.",
            Wants { face: true, point: true, curve: true, ..NOTHING },
        )],
        FeatureNode::Loft(l) => vec![slot(
            "Sections, in order",
            "Click two or more closed shapes or flat faces; a sketch point makes a tip.",
            Wants { region: true, face: true, point: true, curve: l.surface, edge: l.surface, ..NOTHING },
        )],
        FeatureNode::Surface(s) => match &s.op {
            SurfaceOp::Extrude { .. } => vec![slot("Curves", "Click sketch lines (Shift: the whole sketch) or edges of a part.", CURVES)],
            SurfaceOp::Revolve { .. } => vec![
                slot("Curves", "Click sketch lines (Shift: the whole sketch) or edges of a part.", CURVES),
                slot("Axis", "Click a sketch line, or choose an axis below.", Wants { curve: true, ..NOTHING }),
            ],
            SurfaceOp::Sweep { .. } => vec![slot("Curves", "Click sketch lines (Shift: the whole sketch) or edges of a part.", CURVES), slot("Path", "Click the lines or edges to follow.", CURVES)],
            SurfaceOp::Fill { .. } => vec![slot("Border", "Click lines or edges that close a loop.", CURVES)],
            SurfaceOp::Offset { .. } => vec![slot("Faces", "Click faces of one part.", Wants { face: true, ..NOTHING })],
            SurfaceOp::Cut { .. } => vec![
                slot("Parts to split", "Click solids or surfaces.", PARTS),
                slot("Split with", "Click a plane, a flat face or a surface.", Wants { plane: true, part: true, face: true, ..NOTHING }),
            ],
            SurfaceOp::Thicken { .. } => vec![slot("Surface", "Click a surface.", PARTS)],
            SurfaceOp::Sew { .. } => vec![slot("Surfaces", "Click the surfaces to join.", PARTS)],
        },
        FeatureNode::SheetMetal(s) => match &s.op {
            SheetMetalOp::Base { .. } => vec![slot("Shapes", "Click closed sketch shapes.", Wants { region: true, ..NOTHING })],
            SheetMetalOp::Contour { .. } => vec![slot("Lines", "Click a sketch line; all lines of its sketch are used.", Wants { curve: true, ..NOTHING })],
            SheetMetalOp::Flange { .. } => vec![slot("Edges", "Click straight edges of the plate, on the side the wall folds to.", Wants { edge: true, ..NOTHING })],
            SheetMetalOp::FlatPattern { .. } => vec![slot("Folded part", "Click the face that stays flat.", Wants { face: true, ..NOTHING })],
        },
        FeatureNode::Body(b) => {
            let parts = slot("Parts", "Click parts.", PARTS);
            let features = slot("Features", "Click features in the tree: holes, cuts, ribs.", Wants { feature: true, ..NOTHING });
            match &b.op {
                BodyOp::Shell { .. } => vec![
                    slot("Open faces", "Click the faces to leave open; none makes a closed hollow.", Wants { face: true, ..NOTHING }),
                    slot("Part", "Click the part to hollow out.", PARTS),
                ],
                BodyOp::Move { .. } => vec![parts, slot("Turn about", "Click a sketch line, a straight edge or a round face, or choose an axis below.", AXIS)],
                BodyOp::Delete { .. } => vec![parts],
                BodyOp::Circular { .. } => vec![parts, features, slot("Around", "Click a sketch line, a straight edge or a round face, or choose an axis below.", AXIS)],
                BodyOp::Linear { axis2, .. } => {
                    let mut all = vec![parts, features, slot("Direction", "Click a sketch line, a straight edge or a round face, or choose an axis below.", AXIS)];
                    all.extend(axis2.map(|_| slot("Second direction", "Click a sketch line, a straight edge or a round face, or choose an axis below.", AXIS)));
                    all
                }
            }
        }
        FeatureNode::Frame(_) => vec![slot("Lines", "Click sketch lines (Shift: the whole sketch) or straight edges.", CURVES)],
        _ => Vec::new(),
    }
}

fn toggle<T: PartialEq>(list: &mut Vec<T>, item: T) {
    match list.iter().position(|x| *x == item) {
        Some(i) => drop(list.remove(i)),
        None => list.push(item),
    }
}

fn toggle_edge(list: &mut Vec<EdgeRef>, e: EdgeRef) {
    match list.iter().position(|x| x.part_id == e.part_id && x.edge_id == e.edge_id) {
        Some(i) => drop(list.remove(i)),
        None => list.push(e),
    }
}

fn pick_curves(set: &mut CurveSet, p: &Pick) -> bool {
    if let Some((sketch, curve)) = p.curve {
        if p.whole {
            (set.sketch_id, set.curve_ids) = (sketch, Vec::new());
        } else if set.sketch_id != sketch {
            (set.sketch_id, set.curve_ids) = (sketch, vec![curve]);
        } else {
            toggle(&mut set.curve_ids, curve);
            if set.curve_ids.is_empty() {
                set.sketch_id = 0;
            }
        }
        return true;
    }
    p.edge.map(|e| toggle_edge(&mut set.edges, e)).is_some()
}

/// The curves of `set` that a chip stands for, and what it says.
fn curve_chips(set: &CurveSet, ui: &ClientUiState) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if set.sketch_id != 0 {
        let name = sketch_name(ui, set.sketch_id);
        if set.curve_ids.is_empty() {
            out.push(format!("{name}, all lines"));
        }
        out.extend(set.curve_ids.iter().map(|c| format!("{name}, curve {c}")));
    }
    out.extend(set.edges.iter().map(|e| format!("Edge of {}", part_name(ui, e.part_id))));
    out
}

fn remove_curve(set: &mut CurveSet, i: usize) {
    let n = if set.sketch_id == 0 { 0 } else { set.curve_ids.len().max(1) };
    if i >= n {
        set.edges.remove(i - n);
    } else {
        if !set.curve_ids.is_empty() {
            set.curve_ids.remove(i);
        }
        if set.curve_ids.is_empty() {
            set.sketch_id = 0;
        }
    }
}

fn sketch_name(ui: &ClientUiState, id: FeatureId) -> String {
    ui.snapshot.features.iter().find(|f| f.id() == id).map_or_else(|| "Sketch".into(), |f| f.name().to_string())
}

fn part_name(ui: &ClientUiState, id: PartId) -> String {
    ui.snapshot.parts.iter().find(|p| p.part_id == id).map_or_else(|| format!("part {id}"), |p| p.name.clone())
}

fn face_plane(f: &FaceRef) -> Option<SketchPlaneRef> {
    let n = DVec3::from_array(f.normal);
    (n.length() > 0.5).then(|| SketchPlaneRef::PlanarFace { source_face_id: f.face_id, frame: PlaneFrame3::from_origin_normal(DVec3::from_array(f.centroid_mm), n), pin: f.pin })
}

fn same_place(a: &SketchPlaneRef, b: &SketchPlaneRef) -> bool {
    match (a, b) {
        (SketchPlaneRef::PlanarFace { source_face_id: x, .. }, SketchPlaneRef::PlanarFace { source_face_id: y, .. }) => x == y,
        _ => a == b,
    }
}

fn pick_axis(axis: &mut RevolveAxis, p: &Pick) -> bool {
    p.curve.map(|(sketch_id, curve_id)| RevolveAxis::SketchLine { sketch_id, curve_id }).or(p.axis).map(|a| *axis = a).is_some()
}

/// The axis that box `slot` of a move or pattern holds.
fn axis_of(op: &mut BodyOp, slot: usize) -> Option<&mut RevolveAxis> {
    match (op, slot) {
        (BodyOp::Move { axis, .. }, 1) | (BodyOp::Linear { axis, .. } | BodyOp::Circular { axis, .. }, 2) => Some(axis),
        (BodyOp::Linear { axis2, .. }, 3) => axis2.as_mut(),
        _ => None,
    }
}

fn axis_name(a: &RevolveAxis, ui: &ClientUiState) -> String {
    match a {
        RevolveAxis::SketchLine { sketch_id, curve_id } => format!("{}, line {curve_id}", sketch_name(ui, *sketch_id)),
        RevolveAxis::Custom { .. } => "Picked edge or face".into(),
        other => other.label(),
    }
}

/// A frame's lines of one sketch are one entry.
fn pick_frame_line(paths: &mut Vec<CurveSet>, p: &Pick) -> bool {
    let i = match p.curve {
        Some((sketch, _)) => paths.iter().position(|s| s.sketch_id == sketch),
        None => paths.iter().position(|s| s.sketch_id == 0),
    };
    let i = i.unwrap_or_else(|| {
        paths.push(curve_set());
        paths.len() - 1
    });
    let changed = pick_curves(&mut paths[i], p);
    paths.retain(|s| s.sketch_id != 0 || !s.edges.is_empty());
    changed
}

fn pick_section(l: &mut LoftData, p: &Pick) -> bool {
    let new = if let Some((sketch_id, pt_idx)) = p.point {
        LoftSection::Point { sketch_id, pt_idx }
    } else if let Some(e) = p.edge {
        // Edges next to each other in the list make one section.
        if let Some(LoftSection::Edges(edges)) = l.sections.last_mut() {
            toggle_edge(edges, e);
            if edges.is_empty() {
                l.sections.pop();
            }
            return true;
        }
        LoftSection::Edges(vec![e])
    } else if let Some((sketch_id, _)) = p.curve {
        LoftSection::Sketch { sketch_id, region: None }
    } else if let Some(r) = p.region {
        LoftSection::Sketch { sketch_id: r.sketch_id, region: Some(r) }
    } else if let Some(f) = p.face {
        LoftSection::Face(f)
    } else {
        return false;
    };
    let same = |a: &LoftSection| match (a, &new) {
        (LoftSection::Face(x), LoftSection::Face(y)) => x.face_id == y.face_id,
        _ => *a == new,
    };
    match l.sections.iter().position(same) {
        Some(i) => drop(l.sections.remove(i)),
        None => l.sections.push(new),
    }
    true
}

fn pick_hole(h: &mut HoleData, p: &Pick) -> bool {
    if let Some((sketch, i)) = p.point {
        match &mut h.placement {
            HolePlacement::Sketch { sketch_id, points } if *sketch_id == sketch && !points.is_empty() => toggle(points, i),
            other => *other = HolePlacement::Sketch { sketch_id: sketch, points: vec![i] },
        }
        return true;
    }
    if let Some((sketch_id, _)) = p.curve {
        h.placement = HolePlacement::Sketch { sketch_id, points: Vec::new() };
        return true;
    }
    let Some((face, at)) = p.face.as_ref().and_then(face_plane).zip(p.at_mm) else { return false };
    let uv = |f: &PlaneFrame3| {
        let p = f.to_uv(at);
        // A click is no more precise than this; exact numbers are typed.
        [(p.x * 2.0).round() / 2.0, (p.y * 2.0).round() / 2.0]
    };
    match &mut h.placement {
        HolePlacement::Plane { plane, at_mm } if !at_mm.is_empty() && same_place(plane, &face) => at_mm.push(uv(&plane.frame())),
        other => {
            let first = uv(&face.frame());
            *other = HolePlacement::Plane { plane: face, at_mm: vec![first] };
        }
    }
    true
}

/// Puts what was clicked into box `slot` of `f`, or takes it out again. `false`: nothing usable.
pub fn pick(f: &mut FeatureNode, slot: usize, p: &Pick) -> bool {
    // The box after the feature's own ones: parts to join or cut.
    if slot == slots(f).len() {
        let Some(id) = p.part else { return false };
        if let Some((_, all, parts)) = scope(f) {
            *all = false;
            toggle(parts, id);
        }
        return true;
    }
    match f {
        FeatureNode::Hole(h) => pick_hole(h, p),
        FeatureNode::Loft(l) => pick_section(l, p),
        FeatureNode::Frame(fr) => pick_frame_line(&mut fr.paths, p),
        FeatureNode::Body(b) => {
            if let Some(axis) = axis_of(&mut b.op, slot) {
                return pick_axis(axis, p);
            }
            match &mut b.op {
                BodyOp::Shell { part_id, faces, .. } if slot == 0 => {
                    let Some(face) = p.face else { return false };
                    match faces.iter().position(|x| x.face_id == face.face_id) {
                        Some(i) => drop(faces.remove(i)),
                        None => {
                            faces.retain(|x| x.part_id == face.part_id);
                            faces.push(face);
                            *part_id = face.part_id;
                        }
                    }
                    true
                }
                BodyOp::Shell { part_id, faces, .. } => {
                    let Some(id) = p.part else { return false };
                    faces.retain(|f| f.part_id == id);
                    *part_id = id;
                    true
                }
                BodyOp::Linear { features, .. } | BodyOp::Circular { features, .. } if slot == 1 => p.feature.map(|id| toggle(features, id)).is_some(),
                BodyOp::Move { parts, .. } | BodyOp::Delete { parts } | BodyOp::Linear { parts, .. } | BodyOp::Circular { parts, .. } => p.part.map(|id| toggle(parts, id)).is_some(),
            }
        }
        FeatureNode::Surface(s) => match &mut s.op {
            SurfaceOp::Revolve { axis, .. } if slot == 1 => p.curve.map(|(sketch_id, curve_id)| *axis = RevolveAxis::SketchLine { sketch_id, curve_id }).is_some(),
            SurfaceOp::Sweep { path, .. } if slot == 1 => pick_curves(path, p),
            SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Sweep { curves, .. } | SurfaceOp::Fill { curves } => pick_curves(curves, p),
            SurfaceOp::Offset { faces, .. } => {
                let Some(face) = p.face else { return false };
                match faces.iter().position(|x| x.face_id == face.face_id) {
                    Some(i) => drop(faces.remove(i)),
                    None => {
                        faces.retain(|x| x.part_id == face.part_id);
                        faces.push(face);
                    }
                }
                true
            }
            SurfaceOp::Cut { targets, .. } if slot == 0 => p.part.map(|id| toggle(targets, id)).is_some(),
            SurfaceOp::Cut { targets, tool, .. } => {
                let flat = p.face.as_ref().and_then(face_plane);
                // A flat face of the part itself is a plane; a click on another body means the body.
                let body = p.part.filter(|id| !targets.contains(id));
                match (p.plane.clone(), body, flat) {
                    (Some(plane), ..) | (None, None, Some(plane)) => *tool = CutTool::Plane(plane),
                    (None, Some(id), _) => *tool = CutTool::Part(id),
                    _ => return false,
                }
                true
            }
            SurfaceOp::Thicken { part_id, .. } => p.part.map(|id| *part_id = if *part_id == id { 0 } else { id }).is_some(),
            SurfaceOp::Sew { parts, .. } => p.part.map(|id| toggle(parts, id)).is_some(),
        },
        FeatureNode::SheetMetal(s) => match &mut s.op {
            SheetMetalOp::Base { sketch_id, selected_regions, .. } => {
                let Some(r) = p.region else { return false };
                selected_regions.retain(|x| x.sketch_id == r.sketch_id);
                toggle(selected_regions, r);
                *sketch_id = selected_regions.first().map_or(0, |r| r.sketch_id);
                true
            }
            SheetMetalOp::Contour { sketch_id, curve_ids, .. } => {
                let Some((sketch, _)) = p.curve else { return false };
                curve_ids.clear();
                *sketch_id = if *sketch_id == sketch { 0 } else { sketch };
                true
            }
            SheetMetalOp::Flange { edges, .. } => p.edge.map(|e| toggle_edge(edges, e)).is_some(),
            SheetMetalOp::FlatPattern { part_id, face, .. } => {
                let Some(new) = p.face else { return false };
                (*part_id, *face) = (new.part_id, Some(new));
                true
            }
        },
        _ => false,
    }
}

fn chips(f: &FeatureNode, slot: usize, ui: &ClientUiState) -> Vec<String> {
    let names = |ids: &[PartId]| ids.iter().map(|&id| part_name(ui, id)).collect::<Vec<_>>();
    let one = |id: PartId| if id == 0 { Vec::new() } else { vec![part_name(ui, id)] };
    match f {
        FeatureNode::Hole(h) => match &h.placement {
            HolePlacement::Sketch { sketch_id, points } if points.is_empty() => vec![format!("{}, all points and circles", sketch_name(ui, *sketch_id))],
            HolePlacement::Sketch { sketch_id, points } => points.iter().map(|i| format!("{}, point {}", sketch_name(ui, *sketch_id), i + 1)).collect(),
            HolePlacement::Plane { at_mm, .. } => (1..=at_mm.len()).map(|i| format!("Hole {i}")).collect(),
        },
        FeatureNode::Loft(l) => l
            .sections
            .iter()
            .map(|s| match s {
                LoftSection::Sketch { sketch_id, region: Some(r) } => format!("{}, shape {}", sketch_name(ui, *sketch_id), r.region_index + 1),
                LoftSection::Sketch { sketch_id, region: None } => sketch_name(ui, *sketch_id),
                LoftSection::Face(f) => format!("Face of {}", part_name(ui, f.part_id)),
                LoftSection::Edges(e) => format!("{} edges", e.len()),
                LoftSection::Point { sketch_id, .. } => format!("{}, tip", sketch_name(ui, *sketch_id)),
            })
            .collect(),
        FeatureNode::Frame(fr) => {
            let mut out: Vec<String> = fr.paths.iter().flat_map(|p| curve_chips(p, ui)).collect();
            out.extend((1..=fr.lines_mm.len()).map(|i| format!("Line {i}")));
            out
        }
        FeatureNode::Body(b) => {
            if let Some(a) = axis_of(&mut b.op.clone(), slot) {
                return vec![axis_name(a, ui)];
            }
            match &b.op {
                BodyOp::Shell { faces, .. } if slot == 0 => faces.iter().map(|f| format!("Face of {}", part_name(ui, f.part_id))).collect(),
                BodyOp::Shell { part_id, .. } => one(*part_id),
                op if slot == 1 => op.features().iter().map(|&id| sketch_name(ui, id)).collect(),
                op => names(&op.parts()),
            }
        }
        FeatureNode::Surface(s) => match &s.op {
            SurfaceOp::Revolve { axis, .. } if slot == 1 => vec![axis_name(axis, ui)],
            SurfaceOp::Sweep { path, .. } if slot == 1 => curve_chips(path, ui),
            SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Sweep { curves, .. } | SurfaceOp::Fill { curves } => curve_chips(curves, ui),
            SurfaceOp::Offset { faces, .. } => faces.iter().map(|f| format!("Face of {}", part_name(ui, f.part_id))).collect(),
            SurfaceOp::Cut { targets, .. } if slot == 0 => names(targets),
            SurfaceOp::Cut { tool: CutTool::Plane(p), .. } => vec![ui.plane_ref_label(p)],
            SurfaceOp::Cut { tool: CutTool::Part(id), .. } => one(*id),
            SurfaceOp::Thicken { part_id, .. } => one(*part_id),
            SurfaceOp::Sew { parts, .. } => names(parts),
        },
        FeatureNode::SheetMetal(s) => match &s.op {
            SheetMetalOp::Base { selected_regions, .. } => selected_regions.iter().map(|r| format!("{}, shape {}", sketch_name(ui, r.sketch_id), r.region_index + 1)).collect(),
            SheetMetalOp::Contour { sketch_id, .. } => if *sketch_id == 0 { Vec::new() } else { vec![sketch_name(ui, *sketch_id)] },
            SheetMetalOp::Flange { edges, .. } => edges.iter().map(|e| format!("Edge of {}", part_name(ui, e.part_id))).collect(),
            SheetMetalOp::FlatPattern { part_id, .. } => one(*part_id),
        },
        _ => Vec::new(),
    }
}

/// Takes entry `i` out of box `slot`.
fn remove(f: &mut FeatureNode, slot: usize, i: usize) {
    match f {
        FeatureNode::Hole(h) => match &mut h.placement {
            HolePlacement::Sketch { points, .. } if points.len() > 1 => drop(points.remove(i)),
            HolePlacement::Sketch { .. } => h.placement = HolePlacement::Plane { plane: SketchPlaneRef::Datum(DatumPlane::Top), at_mm: Vec::new() },
            HolePlacement::Plane { at_mm, .. } => drop(at_mm.remove(i)),
        },
        FeatureNode::Loft(l) => drop(l.sections.remove(i)),
        FeatureNode::Frame(fr) => {
            let mut i = i;
            for p in &mut fr.paths {
                let n = p.edges.len() + if p.sketch_id == 0 { 0 } else { p.curve_ids.len().max(1) };
                if i < n {
                    remove_curve(p, i);
                    fr.paths.retain(|s| s.sketch_id != 0 || !s.edges.is_empty());
                    return;
                }
                i -= n;
            }
            fr.lines_mm.remove(i);
        }
        FeatureNode::Body(b) => {
            if let Some(axis) = axis_of(&mut b.op, slot) {
                *axis = if slot == 3 { RevolveAxis::WorldY } else { RevolveAxis::WorldZ };
                return;
            }
            match &mut b.op {
                BodyOp::Shell { faces, .. } if slot == 0 => drop(faces.remove(i)),
                BodyOp::Shell { part_id, faces, .. } => {
                    faces.clear();
                    *part_id = 0;
                }
                BodyOp::Linear { features, .. } | BodyOp::Circular { features, .. } if slot == 1 => drop(features.remove(i)),
                BodyOp::Move { parts, .. } | BodyOp::Delete { parts } | BodyOp::Linear { parts, .. } | BodyOp::Circular { parts, .. } => drop(parts.remove(i)),
            }
        }
        FeatureNode::Surface(s) => match &mut s.op {
            SurfaceOp::Revolve { axis, .. } if slot == 1 => *axis = RevolveAxis::WorldZ,
            SurfaceOp::Sweep { path, .. } if slot == 1 => remove_curve(path, i),
            SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Sweep { curves, .. } | SurfaceOp::Fill { curves } => remove_curve(curves, i),
            SurfaceOp::Offset { faces, .. } => drop(faces.remove(i)),
            SurfaceOp::Cut { targets, .. } if slot == 0 => drop(targets.remove(i)),
            SurfaceOp::Cut { tool, .. } => *tool = CutTool::Plane(SketchPlaneRef::Datum(DatumPlane::Top)),
            SurfaceOp::Thicken { part_id, .. } => *part_id = 0,
            SurfaceOp::Sew { parts, .. } => drop(parts.remove(i)),
        },
        FeatureNode::SheetMetal(s) => match &mut s.op {
            SheetMetalOp::Base { selected_regions, .. } => drop(selected_regions.remove(i)),
            SheetMetalOp::Contour { sketch_id, .. } => *sketch_id = 0,
            SheetMetalOp::Flange { edges, .. } => drop(edges.remove(i)),
            SheetMetalOp::FlatPattern { part_id, face, .. } => (*part_id, *face) = (0, None),
        },
        _ => {}
    }
}

/// Why the feature cannot be made yet.
fn missing(f: &FeatureNode) -> Option<&'static str> {
    let none = |s: &CurveSet| s.sketch_id == 0 && s.edges.is_empty();
    let (bad, why) = match f {
        FeatureNode::Hole(h) => (matches!(&h.placement, HolePlacement::Plane { at_mm, .. } if at_mm.is_empty()), "Click where the hole goes."),
        FeatureNode::Loft(l) => (l.sections.len() < 2, "A loft needs two or more sections."),
        FeatureNode::Frame(fr) => {
            if let Some(p) = fr.profile.problem() {
                return Some(p);
            }
            (fr.paths.is_empty() && fr.lines_mm.is_empty(), "Click the lines the members run along.")
        }
        FeatureNode::Surface(s) => match &s.op {
            SurfaceOp::Sweep { curves, path } => (none(curves) || none(path), "Pick curves and a path."),
            SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Fill { curves } => (none(curves), "Pick curves."),
            SurfaceOp::Offset { faces, .. } => (faces.is_empty(), "Pick faces."),
            SurfaceOp::Cut { targets, .. } => (targets.is_empty(), "Pick the parts to split."),
            SurfaceOp::Thicken { part_id, .. } => (*part_id == 0, "Pick a surface."),
            SurfaceOp::Sew { parts, .. } => (parts.len() < 2, "Pick two or more surfaces."),
        },
        FeatureNode::Body(b) => match &b.op {
            BodyOp::Shell { part_id, .. } => (*part_id == 0, "Pick a face or a part."),
            BodyOp::Move { by_mm, angle_deg, parts, .. } if !parts.is_empty() => (*by_mm == [0.0; 3] && *angle_deg == 0.0, "Enter a distance or an angle."),
            BodyOp::Move { .. } | BodyOp::Delete { .. } => (b.op.parts().is_empty(), "Pick parts."),
            BodyOp::Linear { .. } | BodyOp::Circular { .. } => (b.op.parts().is_empty() && b.op.features().is_empty(), "Pick parts or features."),
        },
        FeatureNode::SheetMetal(s) => match &s.op {
            SheetMetalOp::Base { sketch_id, .. } | SheetMetalOp::Contour { sketch_id, .. } => (*sketch_id == 0, "Pick a sketch."),
            SheetMetalOp::Flange { edges, .. } => (edges.is_empty(), "Pick edges."),
            SheetMetalOp::FlatPattern { part_id, .. } => (*part_id == 0, "Pick the folded part."),
        },
        _ => (true, ""),
    };
    bad.then_some(why)
}

impl ModellingDialog {
    pub fn new(feature: FeatureNode) -> Self {
        Self { feature, slot: 0 }
    }

    pub fn editing(&self) -> bool {
        self.feature.id() != 0
    }

    /// What a click may land on now.
    pub fn wants(&self) -> Wants {
        slots(&self.feature).get(self.slot).map_or(PARTS, |s| s.wants)
    }

    /// `(faces, edges)` of parts that are in the selection boxes.
    pub fn picked(&self) -> (Vec<(PartId, u32)>, Vec<(PartId, u32)>) {
        let (mut faces, mut edges) = (Vec::new(), Vec::new());
        let mut add = |list: &[EdgeRef]| edges.extend(list.iter().map(|e| (e.part_id, e.edge_id)));
        match &self.feature {
            FeatureNode::Loft(l) => {
                for s in &l.sections {
                    match s {
                        LoftSection::Face(f) => faces.push((f.part_id, f.face_id)),
                        LoftSection::Edges(e) => add(e),
                        _ => {}
                    }
                }
            }
            FeatureNode::Frame(f) => f.paths.iter().for_each(|p| add(&p.edges)),
            FeatureNode::Body(BodyData { op: BodyOp::Shell { faces: f, .. }, .. }) => faces.extend(f.iter().map(|f| (f.part_id, f.face_id))),
            FeatureNode::Surface(s) => match &s.op {
                SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Fill { curves } => add(&curves.edges),
                SurfaceOp::Sweep { curves, path } => {
                    add(&curves.edges);
                    add(&path.edges);
                }
                SurfaceOp::Offset { faces: f, .. } => faces.extend(f.iter().map(|f| (f.part_id, f.face_id))),
                _ => {}
            },
            FeatureNode::SheetMetal(s) => match &s.op {
                SheetMetalOp::Flange { edges: e, .. } => add(e),
                SheetMetalOp::FlatPattern { face: Some(f), .. } => faces.push((f.part_id, f.face_id)),
                _ => {}
            },
            _ => {}
        }
        (faces, edges)
    }

    /// Sketch regions in the selection boxes.
    pub fn regions(&self) -> Vec<RegionRef> {
        match &self.feature {
            FeatureNode::Loft(l) => l.sections.iter().filter_map(|s| if let LoftSection::Sketch { region, .. } = s { *region } else { None }).collect(),
            FeatureNode::SheetMetal(SheetMetalData { op: SheetMetalOp::Base { selected_regions, .. }, .. }) => selected_regions.clone(),
            _ => Vec::new(),
        }
    }

    pub fn click(&mut self, p: &Pick, rpc: &RpcClientHandle) -> bool {
        let changed = pick(&mut self.feature, self.slot, p);
        if changed {
            self.show_preview(rpc);
        }
        changed
    }

    /// A click on a plane or a sketch in the tree. `false`: the box takes neither.
    pub fn click_in_tree(&mut self, node: &FeatureNode, rpc: &RpcClientHandle) -> bool {
        let wants = self.wants();
        let pick = match node {
            f if wants.feature && f.id() != self.feature.id() && f.mode().is_some() => Pick { feature: Some(f.id()), ..Default::default() },
            FeatureNode::Plane(p) if wants.plane => Pick { plane: Some(SketchPlaneRef::CustomPlane { plane_id: p.id, frame: p.frame }), ..Default::default() },
            FeatureNode::Sketch(s) if wants.region || wants.curve => {
                // An axis is one line; a plate is made of shapes, all others take the whole sketch.
                let axis = wants.axis || matches!(self.feature, FeatureNode::Surface(SurfaceData { op: SurfaceOp::Revolve { .. }, .. })) && self.slot == 1;
                let region = matches!(self.feature, FeatureNode::SheetMetal(SheetMetalData { op: SheetMetalOp::Base { .. }, .. }));
                if (axis && s.curves.len() != 1) || (region && s.regions.is_empty()) {
                    return false;
                }
                let Some(first) = s.curves.first() else { return false };
                Pick { curve: (!region).then(|| (s.id, first.id())), region: region.then(|| RegionRef::new(s.id, 0)), whole: true, ..Default::default() }
            }
            _ => return false,
        };
        self.click(&pick, rpc)
    }

    pub fn click_datum_plane(&mut self, plane: DatumPlane, rpc: &RpcClientHandle) -> bool {
        self.wants().plane && self.click(&Pick { plane: Some(SketchPlaneRef::Datum(plane)), ..Default::default() }, rpc)
    }

    pub fn show_preview(&self, rpc: &RpcClientHandle) {
        rpc.set_preview(missing(&self.feature).is_none().then(|| self.feature.clone()));
    }
}

impl ClientUiState {
    /// Opens the dialog of a tool, with what is selected already in it.
    pub fn open_modelling_dialog(&mut self, kind: Kind, rpc: &RpcClientHandle) {
        if self.refuse_edit() {
            return;
        }
        let mut dlg = ModellingDialog::new(kind.new_feature(&self.snapshot.features));
        let wants = dlg.wants();
        let mut picks: Vec<Pick> = Vec::new();
        if wants.region {
            picks.extend(self.selected_regions.iter().map(|r| Pick { region: Some(*r), ..Default::default() }));
        }
        if wants.edge {
            picks.extend(self.selected_edges.iter().filter_map(|k| {
                let part = self.snapshot.parts.iter().find(|p| Some(p.part_id) == k.owner.part_id())?;
                let e = part.mesh.edges.iter().find(|e| e.edge_id == k.edge_id)?;
                let (a, b) = (e.points_mm.first()?, e.points_mm.last()?);
                let mid = [0, 1, 2].map(|i| f64::from(a[i] + b[i]) * 0.5);
                let edge = EdgeRef { part_id: part.part_id, edge_id: e.edge_id, local_edge_index: e.local_edge_index, midpoint_mm: mid, pin: Default::default() };
                Some(Pick { edge: Some(edge), ..Default::default() })
            }));
        }
        if wants.curve {
            picks.extend(self.selected_sketch_curves_3d.iter().map(|c| Pick { curve: Some(*c), ..Default::default() }));
        }
        if wants.face {
            picks.extend(self.selected_faces.iter().filter_map(|k| {
                let face = self.any_face_ref(k.face_id)?;
                Some(Pick { face: Some(face), at_mm: Some(DVec3::from_array(face.centroid_mm)), ..Default::default() })
            }));
        }
        if wants.part {
            picks.extend(self.selected_part_ids.iter().map(|id| Pick { part: Some(*id), ..Default::default() }));
        }
        for p in &picks {
            pick(&mut dlg.feature, 0, p);
        }
        self.close_all_dialogs(rpc);
        self.clear_all_selection();
        dlg.show_preview(rpc);
        self.modelling_dialog = Some(dlg);
        self.geometry_dirty = true;
        self.overlay_dirty = true;
    }

    /// Any face, curved ones too (those have no normal or centre).
    pub fn any_face_ref(&self, face_id: u32) -> Option<FaceRef> {
        self.make_face_ref(face_id).or_else(|| {
            let part = self.snapshot.parts.iter().find(|p| p.mesh.faces.iter().any(|f| f.face_id == face_id && !matches!(f.kind, FaceSurfaceKind::Plane { .. })))?;
            Some(FaceRef { part_id: part.part_id, face_id, centroid_mm: [0.0; 3], normal: [0.0; 3], pin: Default::default() })
        })
    }
}

// ---------------------------------------------------------------- the window

fn num(ui: &mut egui::Ui, label: &str, v: &mut f64, range: std::ops::RangeInclusive<f64>, unit: &str) -> bool {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(DragValue::new(v).speed(0.1).range(range).max_decimals(3).suffix(unit)).changed()
    })
    .inner
}

const MM: &str = " mm";
const DEG: &str = "°";
const LEN: std::ops::RangeInclusive<f64> = 0.01..=100_000.0;
const ANY: std::ops::RangeInclusive<f64> = -100_000.0..=100_000.0;

fn choice<T: PartialEq + Copy>(ui: &mut egui::Ui, v: &mut T, options: &[(T, &str)]) -> bool {
    ui.horizontal(|ui| options.iter().fold(false, |c, (o, l)| ui.selectable_value(v, *o, *l).changed() || c)).inner
}

fn draw_hole(ui: &mut egui::Ui, h: &mut HoleData) -> bool {
    let mut live = false;
    // The screw is read back from the numbers, so it is never out of step with them.
    let fits = [(HoleFit::Close, "Close"), (HoleFit::Normal, "Normal"), (HoleFit::Loose, "Loose"), (HoleFit::Tapped, "Thread")];
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let found = SCREW_SIZES.iter().find_map(|s| {
        if let Some(t) = &h.thread {
            return (s.thread() == *t && near(s.tap_drill_mm, h.diameter_mm)).then_some((s, HoleFit::Tapped));
        }
        fits[..3].iter().find(|(f, _)| near(s.diameter(*f), h.diameter_mm)).map(|(f, _)| (s, *f))
    });
    let mut set: Option<(&ScrewSize, HoleFit)> = None;
    ui.horizontal(|ui| {
        ui.label("For screw:");
        egui::ComboBox::from_id_salt("hole_screw").selected_text(found.map_or("Own size", |(s, _)| s.name)).show_ui(ui, |ui| {
            for s in &SCREW_SIZES {
                if ui.selectable_label(found.is_some_and(|f| f.0.name == s.name), s.name).clicked() {
                    set = Some((s, found.map_or(HoleFit::Normal, |f| f.1)));
                }
            }
        });
        if let Some((s, fit)) = found {
            for (f, label) in fits {
                if ui.selectable_label(fit == f, label).clicked() {
                    set = Some((s, f));
                }
            }
        }
    });
    if let Some((s, fit)) = set {
        h.diameter_mm = s.diameter(fit);
        h.thread = (fit == HoleFit::Tapped).then(|| s.thread());
        h.style = match h.style {
            HoleStyle::Plain => HoleStyle::Plain,
            HoleStyle::Counterbore { .. } => s.counterbore(),
            HoleStyle::Countersink { .. } => s.countersink(),
        };
        live = true;
    }
    if num(ui, "Diameter:", &mut h.diameter_mm, LEN, MM) {
        h.thread = None;
        live = true;
    }
    let screw = set.or(found).map(|f| f.0);
    ui.horizontal(|ui| {
        if ui.selectable_label(h.style == HoleStyle::Plain, "Plain").clicked() {
            h.style = HoleStyle::Plain;
            live = true;
        }
        if ui.selectable_label(matches!(h.style, HoleStyle::Counterbore { .. }), "Counterbore").clicked() {
            h.style = screw.map_or(HoleStyle::Counterbore { diameter_mm: h.diameter_mm * 1.8, depth_mm: h.diameter_mm }, ScrewSize::counterbore);
            live = true;
        }
        if ui.selectable_label(matches!(h.style, HoleStyle::Countersink { .. }), "Countersink").clicked() {
            h.style = screw.map_or(HoleStyle::Countersink { diameter_mm: h.diameter_mm * 2.0, angle_deg: 90.0 }, ScrewSize::countersink);
            live = true;
        }
    });
    match &mut h.style {
        HoleStyle::Plain => {}
        HoleStyle::Counterbore { diameter_mm, depth_mm } => {
            live |= num(ui, "Counterbore diameter:", diameter_mm, LEN, MM);
            live |= num(ui, "Counterbore depth:", depth_mm, LEN, MM);
        }
        HoleStyle::Countersink { diameter_mm, angle_deg } => {
            live |= num(ui, "Countersink diameter:", diameter_mm, LEN, MM);
            live |= num(ui, "Countersink angle:", angle_deg, 10.0..=170.0, DEG);
        }
    }
    ui.horizontal(|ui| {
        if ui.selectable_label(h.depth == HoleDepth::Through, "All the way through").clicked() {
            h.depth = HoleDepth::Through;
            live = true;
        }
        if ui.selectable_label(h.depth != HoleDepth::Through, "To a depth").clicked() && h.depth == HoleDepth::Through {
            h.depth = HoleDepth::Blind { depth_mm: h.diameter_mm * 3.0, tip_angle_deg: 118.0 };
            live = true;
        }
    });
    if let HoleDepth::Blind { depth_mm, tip_angle_deg } = &mut h.depth {
        live |= num(ui, "Depth:", depth_mm, LEN, MM);
        live |= num(ui, "Tip angle (0 = flat):", tip_angle_deg, 0.0..=170.0, DEG);
    }
    live |= ui.checkbox(&mut h.flip, "Other direction").changed();
    if let HolePlacement::Plane { at_mm, .. } = &mut h.placement
        && !at_mm.is_empty()
    {
        ui.label("Positions from the middle of the face:");
        egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
            for (i, p) in at_mm.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}:", i + 1));
                    for v in p {
                        live |= ui.add(DragValue::new(v).speed(0.1).max_decimals(3).suffix(MM)).changed();
                    }
                });
            }
        });
    }
    live
}

fn draw_loft(ui: &mut egui::Ui, l: &mut LoftData) -> bool {
    let mut live = choice(ui, &mut l.surface, &[(false, "Solid"), (true, "Surface")]);
    live |= choice(ui, &mut l.ruled, &[(false, "Smooth"), (true, "Straight between sections")]);
    if l.sections.len() > 2 && ui.button("Reverse order").clicked() {
        l.sections.reverse();
        live = true;
    }
    live
}

fn draw_axis(ui: &mut egui::Ui, axis: &mut RevolveAxis) -> bool {
    choice(
        ui,
        axis,
        &[(RevolveAxis::WorldX, "X"), (RevolveAxis::WorldY, "Y"), (RevolveAxis::WorldZ, "Z"), (RevolveAxis::SketchU, "Sketch across"), (RevolveAxis::SketchV, "Sketch up")],
    )
}

fn draw_surface(ui: &mut egui::Ui, op: &mut SurfaceOp) -> bool {
    match op {
        SurfaceOp::Extrude { depth_mm, symmetric, .. } => num(ui, "Depth:", depth_mm, ANY, MM) | ui.checkbox(symmetric, "Both ways").changed(),
        SurfaceOp::Revolve { axis, angle_deg, symmetric, .. } => {
            draw_axis(ui, axis) | num(ui, "Angle:", angle_deg, -360.0..=360.0, DEG) | ui.checkbox(symmetric, "Both ways").changed()
        }
        SurfaceOp::Sweep { .. } | SurfaceOp::Fill { .. } => false,
        SurfaceOp::Offset { distance_mm, .. } => num(ui, "Distance (0 = copy in place):", distance_mm, ANY, MM),
        SurfaceOp::Cut { keep, tool, keep_tool, .. } => {
            let keep = choice(ui, keep, &[(CutKeep::Both, "Keep both"), (CutKeep::Front, "Front only"), (CutKeep::Back, "Back only")]);
            keep | (matches!(tool, CutTool::Part(_)) && ui.checkbox(keep_tool, "Keep the cutting body").changed())
        }
        SurfaceOp::Thicken { thickness_mm, symmetric, .. } => num(ui, "Thickness:", thickness_mm, ANY, MM) | ui.checkbox(symmetric, "Half to each side").changed(),
        SurfaceOp::Sew { tolerance_mm, .. } => num(ui, "Largest gap:", tolerance_mm, 0.0001..=10.0, MM),
    }
}

fn draw_params(ui: &mut egui::Ui, p: &mut SheetParams) -> bool {
    num(ui, "Thickness:", &mut p.thickness_mm, LEN, MM)
        | num(ui, "Bend radius (inside):", &mut p.radius_mm, 0.0..=1000.0, MM)
        | num(ui, "K-factor:", &mut p.k_factor, 0.0..=1.0, "")
}

fn draw_sheet(ui: &mut egui::Ui, op: &mut SheetMetalOp) -> bool {
    match op {
        SheetMetalOp::Base { flip, params, .. } => draw_params(ui, params) | ui.checkbox(flip, "Other side").changed(),
        SheetMetalOp::Contour { width_mm, symmetric, flip, params, .. } => {
            num(ui, "Width:", width_mm, ANY, MM) | ui.checkbox(symmetric, "Both ways").changed() | draw_params(ui, params) | ui.checkbox(flip, "Thickness on the other side").changed()
        }
        SheetMetalOp::Flange { length_mm, angle_deg, radius_mm, gap_start_mm, gap_end_mm, inside, flip, .. } => {
            let mut live = num(ui, "Height (outside):", length_mm, LEN, MM) | num(ui, "Angle:", angle_deg, 1.0..=180.0, DEG);
            let mut own = radius_mm.is_some();
            ui.horizontal(|ui| {
                if ui.checkbox(&mut own, "Own bend radius").changed() {
                    *radius_mm = own.then_some(SheetParams::default().radius_mm);
                    live = true;
                }
                if let Some(r) = radius_mm {
                    live |= ui.add(DragValue::new(r).speed(0.1).range(0.0..=1000.0).suffix(MM)).changed();
                }
            });
            live |= num(ui, "Gap at the start:", gap_start_mm, 0.0..=100_000.0, MM) | num(ui, "Gap at the end:", gap_end_mm, 0.0..=100_000.0, MM);
            live | ui.checkbox(inside, "Keep the outside size of the plate").changed() | ui.checkbox(flip, "Fold the other way").changed()
        }
        SheetMetalOp::FlatPattern { k_factor, .. } => {
            let mut own = k_factor.is_some();
            let mut live = false;
            ui.horizontal(|ui| {
                if ui.checkbox(&mut own, "Own K-factor").changed() {
                    *k_factor = own.then_some(SheetParams::default().k_factor);
                    live = true;
                }
                if let Some(k) = k_factor {
                    live |= ui.add(DragValue::new(k).speed(0.01).range(0.0..=1.0)).changed();
                }
            });
            ui.weak("The flat part follows the folded one, holes included. Export it as DXF from its top face; bends get their own layers.");
            live
        }
    }
}

fn draw_frame(ui: &mut egui::Ui, f: &mut FrameData) -> bool {
    let mut live = false;
    egui::ComboBox::from_id_salt("frame_profile").width(200.0).selected_text(f.profile.label()).show_ui(ui, |ui| {
        for p in FRAME_PROFILES.iter().chain(&[FrameProfile::Flat { w_mm: 40.0, h_mm: 5.0 }, FrameProfile::Round { d_mm: 20.0 }]) {
            live |= ui.selectable_value(&mut f.profile, *p, p.label()).changed();
        }
    });
    let fields: Vec<(&str, &mut f64)> = match &mut f.profile {
        FrameProfile::RectTube { w_mm, h_mm, wall_mm, radius_mm } => vec![("Width:", w_mm), ("Height:", h_mm), ("Wall:", wall_mm), ("Corner radius:", radius_mm)],
        FrameProfile::RoundTube { d_mm, wall_mm } => vec![("Diameter:", d_mm), ("Wall:", wall_mm)],
        FrameProfile::Angle { w_mm, h_mm, t_mm } => vec![("Width:", w_mm), ("Height:", h_mm), ("Thickness:", t_mm)],
        FrameProfile::Channel { w_mm, h_mm, web_mm, flange_mm } | FrameProfile::IBeam { w_mm, h_mm, web_mm, flange_mm } => {
            vec![("Width:", w_mm), ("Height:", h_mm), ("Web:", web_mm), ("Flange:", flange_mm)]
        }
        FrameProfile::Flat { w_mm, h_mm } => vec![("Width:", w_mm), ("Height:", h_mm)],
        FrameProfile::Round { d_mm } => vec![("Diameter:", d_mm)],
    };
    for (label, v) in fields {
        live |= num(ui, label, v, 0.0..=10_000.0, MM);
    }
    live |= num(ui, "Turn the profile:", &mut f.rotation_deg, -360.0..=360.0, DEG);
    ui.label("Corners:");
    live | choice(ui, &mut f.corner, &[(FrameCorner::Miter, "Mitred"), (FrameCorner::Butt, "One runs through"), (FrameCorner::None, "Not trimmed")])
}

fn how_many(ui: &mut egui::Ui, label: &str, n: &mut u32) -> bool {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(DragValue::new(n).speed(0.05).range(2..=inventia_protocol::MAX_PATTERN)).changed()
    })
    .inner
}

const XYZ: [(RevolveAxis, &str); 3] = [(RevolveAxis::WorldX, "X"), (RevolveAxis::WorldY, "Y"), (RevolveAxis::WorldZ, "Z")];

fn draw_body(ui: &mut egui::Ui, op: &mut BodyOp) -> bool {
    match op {
        BodyOp::Shell { thickness_mm, outside, .. } => num(ui, "Wall thickness:", thickness_mm, LEN, MM) | ui.checkbox(outside, "Wall on the outside").changed(),
        BodyOp::Move { by_mm, axis, angle_deg, copy, .. } => {
            let mut live = by_mm.iter_mut().zip(["Along X:", "Along Y:", "Along Z:"]).fold(false, |l, (v, label)| num(ui, label, v, ANY, MM) || l);
            live |= num(ui, "Turn by:", angle_deg, -360.0..=360.0, DEG);
            ui.label("Turn about:");
            live | choice(ui, axis, &XYZ) | ui.checkbox(copy, "Keep the original (copy)").changed()
        }
        BodyOp::Delete { .. } => {
            ui.weak("The parts are gone from here on; delete this feature to have them back.");
            false
        }
        BodyOp::Linear { parts, join, axis, spacing_mm, count, axis2, spacing2_mm, count2, .. } => {
            let mut live = choice(ui, axis, &XYZ) | how_many(ui, "Number, with the original:", count) | num(ui, "Spacing:", spacing_mm, ANY, MM);
            let mut grid = axis2.is_some();
            if ui.checkbox(&mut grid, "Second direction").changed() {
                *axis2 = grid.then_some(if *axis == RevolveAxis::WorldY { RevolveAxis::WorldX } else { RevolveAxis::WorldY });
                *count2 = (*count2).max(2);
                live = true;
            }
            if let Some(a) = axis2 {
                ui.push_id("second", |ui| live |= choice(ui, a, &XYZ) | how_many(ui, "Number:", count2) | num(ui, "Spacing:", spacing2_mm, ANY, MM));
            }
            live | (!parts.is_empty() && ui.checkbox(join, "Join the copies with the original").changed())
        }
        BodyOp::Circular { parts, join, axis, angle_deg, count, .. } => {
            let live = choice(ui, axis, &XYZ) | how_many(ui, "Number, with the original:", count) | num(ui, "Angle (360 = all around):", angle_deg, -360.0..=360.0, DEG);
            live | (!parts.is_empty() && ui.checkbox(join, "Join the copies with the original").changed())
        }
    }
}

fn window_title(f: &FeatureNode) -> &'static str {
    match f {
        FeatureNode::Hole(_) => "Hole",
        FeatureNode::Loft(_) => "Loft",
        FeatureNode::Surface(s) => s.op.label(),
        FeatureNode::SheetMetal(s) => s.op.label(),
        FeatureNode::Body(b) => b.op.label(),
        _ => "Frame",
    }
}

pub fn draw(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.modelling_dialog.take() else { return };
    let enter = crate::widgets::enter_confirms(ctx);
    let (mut live, mut done, mut cancel) = (false, false, false);
    let title = format!("{} {}", if dlg.editing() { "Edit" } else { "New" }, window_title(&dlg.feature));
    egui::Window::new(title)
        .id(egui::Id::new("modelling_dialog"))
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            if let Some((Some(mode), ..)) = scope(&mut dlg.feature) {
                live |= choice(ui, mode, &[(ExtrudeMode::New, "New"), (ExtrudeMode::Add, "Add"), (ExtrudeMode::Remove, "Remove (Cut)")]);
                ui.separator();
            }
            let boxes = slots(&dlg.feature);
            for (i, s) in boxes.iter().enumerate() {
                let (clicked, removed) = selection_box(ui, s.title, dlg.slot == i, &chips(&dlg.feature, i, ui_state), s.hint);
                if clicked {
                    dlg.slot = i;
                }
                if let Some(k) = removed {
                    remove(&mut dlg.feature, i, k);
                    live = true;
                }
            }
            ui.separator();
            let all_label = if matches!(dlg.feature, FeatureNode::Hole(_)) { "Drill through every part in the way" } else { "Merge with all bodies" };
            live |= match &mut dlg.feature {
                FeatureNode::Hole(h) => draw_hole(ui, h),
                FeatureNode::Loft(l) => draw_loft(ui, l),
                FeatureNode::Surface(s) => draw_surface(ui, &mut s.op),
                FeatureNode::SheetMetal(s) => draw_sheet(ui, &mut s.op),
                FeatureNode::Frame(f) => draw_frame(ui, f),
                FeatureNode::Body(b) => draw_body(ui, &mut b.op),
                _ => false,
            };
            let mut has_scope = false;
            if let Some((mode, all, parts)) = scope(&mut dlg.feature)
                && mode.is_none_or(|m| *m != ExtrudeMode::New)
            {
                has_scope = true;
                let mut active = dlg.slot == boxes.len();
                crate::feature_dialogs::draw_merge_scope(ui, all_label, all, &mut active, parts, ui_state, &mut live);
                dlg.slot = if active { boxes.len() } else { dlg.slot.min(boxes.len() - 1) };
            }
            if !has_scope {
                dlg.slot = dlg.slot.min(boxes.len() - 1);
            }
            ui.separator();
            let why = missing(&dlg.feature);
            ui.horizontal(|ui| {
                let ok = ui.add_enabled(why.is_none(), egui::Button::new(if dlg.editing() { "Done" } else { "Create" }));
                done = ok.clicked() || (enter && why.is_none());
                cancel = ui.button("Cancel").clicked();
                if let Some(why) = why {
                    ui.label(RichText::new(why).weak());
                }
            });
        });
    if done {
        rpc.send(ClientRequest::UpsertFeature { feature: dlg.feature.clone() });
    } else if live {
        dlg.show_preview(rpc);
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
    if done || cancel {
        // Last: a change to the document drops a preview request that is still waiting.
        rpc.send(ClientRequest::SetRollback { before_feature_id: None });
        rpc.set_preview(None);
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    } else {
        ui_state.modelling_dialog = Some(dlg);
    }
}

/// Every frame member of the part studio, equal ones counted together.
pub fn draw_cut_list(ctx: &egui::Context, ui_state: &mut ClientUiState) {
    if !ui_state.cut_list_open {
        return;
    }
    let rows = inventia_protocol::cut_list(&ui_state.snapshot.parts);
    let mut open = true;
    egui::Window::new("Cut list")
        .open(&mut open)
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            if rows.is_empty() {
                ui.weak("No frame members here. Draw the frame as lines in a sketch, then use Frame.");
                return;
            }
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                egui::Grid::new("cut_list").num_columns(4).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                    for h in ["Count", "Profile", "Length", "End cuts"] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for r in &rows {
                        ui.label(r.count.to_string());
                        ui.label(&r.beam.profile);
                        ui.label(format!("{:.1} mm", r.beam.length_mm));
                        ui.label(format!("{:.1}° / {:.1}°", r.beam.end_angles_deg[0], r.beam.end_angles_deg[1]));
                        ui.end_row();
                    }
                });
            });
            let mut total: Vec<(&str, f64)> = Vec::new();
            for r in &rows {
                let length = r.beam.length_mm * r.count as f64;
                match total.iter_mut().find(|t| t.0 == r.beam.profile) {
                    Some(t) => t.1 += length,
                    None => total.push((&r.beam.profile, length)),
                }
            }
            ui.separator();
            for (profile, mm) in total {
                ui.label(format!("{profile}: {:.2} m in total", mm / 1000.0));
            }
            if ui.button("Copy as table").on_hover_text("Paste it into a spreadsheet").clicked() {
                ui.ctx().copy_text(cut_list_text(&rows));
            }
        });
    ui_state.cut_list_open = open;
}

fn cut_list_text(rows: &[inventia_protocol::CutListRow]) -> String {
    let mut out = String::from("Count\tProfile\tLength mm\tEnd cut 1 deg\tEnd cut 2 deg\n");
    for r in rows {
        out += &format!("{}\t{}\t{:.1}\t{:.1}\t{:.1}\n", r.count, r.beam.profile, r.beam.length_mm, r.beam.end_angles_deg[0], r.beam.end_angles_deg[1]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;
    use inventia_math::{DVec2, SketchCurve, Vec2};
    use inventia_protocol::{DocumentSnapshot, SketchData};
    use inventia_render::OrbitCamera;

    /// The 10 x 10 plate (face 7, edge 3), and a sketch 20 mm beside it: lines 1 and 2 in an L,
    /// and a free point (index 3).
    fn studio() -> (ClientUiState, OrbitCamera, RpcClientHandle) {
        let mut ui = ClientUiState::default();
        let mut sk = SketchData::new(5, "Sketch 1".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        sk.points = [(30.0, 0.0), (40.0, 0.0), (40.0, 10.0), (32.0, 8.0)].map(|(x, y)| DVec2::new(x, y)).to_vec();
        sk.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }, SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 }];
        ui.snapshot = DocumentSnapshot { parts: vec![crate::measure::tests::plate_part()], features: vec![FeatureNode::Sketch(sk)], ..Default::default() };
        ui.show_datums = false;
        let mut cam = OrbitCamera { target: inventia_math::Vec3::new(20.0, 5.0, 0.0), distance_mm: 90.0, ..Default::default() };
        cam.view_datum(DatumPlane::Top);
        (ui, cam, RpcClientHandle::detached_for_test())
    }

    const VP: Vec2 = Vec2::new(800.0, 600.0);

    fn click(ui: &mut ClientUiState, cam: &mut OrbitCamera, rpc: &RpcClientHandle, at: [f32; 3]) {
        let px = cam.world_to_screen(at, VP).unwrap();
        crate::viewport_input::update_hover_and_sketch_cursor(ui, cam, px, VP);
        crate::viewport_input::handle_viewport_left_down(ui, rpc, cam, px, VP, 1.0);
    }

    fn feature(ui: &ClientUiState) -> &FeatureNode {
        &ui.modelling_dialog.as_ref().expect("the dialog is open").feature
    }

    fn create(ui: &mut ClientUiState, rpc: &RpcClientHandle, button: &str) -> FeatureNode {
        rpc.take_queued();
        let mut h = UiHarness::new();
        let mut draw_it = |ctx: &egui::Context| draw(ctx, ui, rpc);
        h.settle(&mut draw_it);
        h.click_exact_text(button, &mut draw_it);
        assert!(ui.modelling_dialog.is_none(), "closed");
        let (sent, preview) = rpc.take_queued();
        assert!(matches!(preview, Some(None)), "the preview is taken back");
        sent.into_iter().find_map(|r| if let ClientRequest::UpsertFeature { feature } = r { Some(feature) } else { None }).expect("sent")
    }

    #[test]
    fn holes_go_where_a_face_is_clicked() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::Hole, &rpc);
        assert!(missing(feature(&ui)).is_some(), "nowhere yet");
        click(&mut ui, &mut cam, &rpc, [3.0, 4.0, 0.0]);
        click(&mut ui, &mut cam, &rpc, [7.0, 4.0, 0.0]);
        assert!(matches!(rpc.take_queued().1, Some(Some(FeatureNode::Hole(_)))), "shown at once");
        let FeatureNode::Hole(h) = create(&mut ui, &rpc, "Create") else { panic!() };
        let HolePlacement::Plane { plane: plane @ SketchPlaneRef::PlanarFace { source_face_id: 7, .. }, at_mm } = &h.placement else { panic!("{:?}", h.placement) };
        let at: Vec<DVec3> = at_mm.iter().map(|p| plane.frame().to_world(DVec2::from_array(*p))).collect();
        assert!(at[0].distance(DVec3::new(3.0, 4.0, 0.0)) < 0.5 && at[1].distance(DVec3::new(7.0, 4.0, 0.0)) < 0.5, "{at:?}");
        assert_eq!((h.id, h.name.as_str(), h.diameter_mm), (0, "Hole 1", 6.6));
    }

    #[test]
    fn holes_go_to_sketch_points_and_take_screw_sizes() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::Hole, &rpc);
        click(&mut ui, &mut cam, &rpc, [32.0, 8.0, 0.0]);
        assert!(matches!(feature(&ui), FeatureNode::Hole(h) if h.placement == HolePlacement::Sketch { sketch_id: 5, points: vec![3] }));
        let mut h = UiHarness::new();
        let mut draw_it = |ctx: &egui::Context| draw(ctx, &mut ui, &rpc);
        h.settle(&mut draw_it);
        h.click_exact_text("Counterbore", &mut draw_it);
        h.click_exact_text("Thread", &mut draw_it);
        assert!(matches!(feature(&ui), FeatureNode::Hole(h) if h.diameter_mm == 5.0 && h.thread.as_ref().unwrap().size == "M6x1" && h.style == SCREW_SIZES[5].counterbore()));
    }

    #[test]
    fn a_selection_box_takes_lines_and_gives_them_back() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::SurfaceExtrude, &rpc);
        let set = |ui: &ClientUiState| match feature(ui) {
            FeatureNode::Surface(SurfaceData { op: SurfaceOp::Extrude { curves, .. }, .. }) => curves.clone(),
            f => panic!("{f:?}"),
        };
        click(&mut ui, &mut cam, &rpc, [35.0, 0.0, 0.0]);
        click(&mut ui, &mut cam, &rpc, [40.0, 5.0, 0.0]);
        click(&mut ui, &mut cam, &rpc, [5.0, 0.0, 0.0]);
        assert_eq!((set(&ui).sketch_id, set(&ui).curve_ids, set(&ui).edges.len()), (5, vec![1, 2], 1));
        // The face of the plate is not something this box takes.
        click(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert_eq!(set(&ui).edges.len(), 1);
        assert_eq!(ui.modelling_dialog.as_ref().unwrap().picked().1, vec![(1, 3)], "lit up in the view");
        click(&mut ui, &mut cam, &rpc, [35.0, 0.0, 0.0]);
        assert_eq!(set(&ui).curve_ids, vec![2]);
        ui.shift_held = true;
        click(&mut ui, &mut cam, &rpc, [35.0, 0.0, 0.0]);
        assert_eq!((set(&ui).sketch_id, set(&ui).curve_ids), (5, vec![]), "the whole sketch");
    }

    #[test]
    fn a_frame_follows_the_lines_clicked_first() {
        let (mut ui, _, rpc) = studio();
        ui.selected_sketch_curves_3d = vec![(5, 2), (5, 1)];
        ui.open_modelling_dialog(Kind::Frame, &rpc);
        assert!(matches!(rpc.take_queued().1, Some(Some(FeatureNode::Frame(_)))), "ready at once");
        let FeatureNode::Frame(f) = create(&mut ui, &rpc, "Create") else { panic!() };
        assert_eq!(f.paths, vec![CurveSet { sketch_id: 5, curve_ids: vec![2, 1], edges: vec![] }]);
    }

    #[test]
    fn parts_are_picked_in_the_view_and_editing_keeps_the_feature() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::Split, &rpc);
        click(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert!(matches!(feature(&ui), FeatureNode::Surface(SurfaceData { op: SurfaceOp::Cut { targets, .. }, .. }) if targets == &[1]));
        let mut made = create(&mut ui, &rpc, "Create");
        made.set_id(9);
        ui.snapshot.features.push(made.clone());
        crate::tree_panel::start_edit_feature(made.clone(), &mut ui, &mut cam, &rpc);
        assert!(ui.editing_feature_dialog_open() && ui.has_open_dialog());
        assert_eq!(create(&mut ui, &rpc, "Done"), made);
    }

    #[test]
    fn every_tool_opens_its_window_and_waits_for_a_selection() {
        for kind in [
            Kind::Hole, Kind::Loft, Kind::SurfaceExtrude, Kind::SurfaceRevolve, Kind::SurfaceSweep, Kind::Fill, Kind::Offset, Kind::Split, Kind::Thicken, Kind::Sew,
            Kind::SheetBase, Kind::Contour, Kind::Flange, Kind::FlatPattern, Kind::Frame,
            Kind::Shell, Kind::MovePart, Kind::CopyPart, Kind::DeletePart, Kind::LinearPattern, Kind::CircularPattern,
        ] {
            let (mut ui, _, rpc) = studio();
            ui.open_modelling_dialog(kind, &rpc);
            let mut h = UiHarness::new();
            h.settle(|ctx| draw(ctx, &mut ui, &rpc));
            assert!(h.has_text("Create") && h.has_text("Cancel"), "{kind:?}");
            assert!(missing(feature(&ui)).is_some(), "{kind:?} has nothing to work on");
            assert!(!matches!(rpc.take_queued().1, Some(Some(_))), "{kind:?}: no preview of nothing");
            ui.snapshot.read_only = true;
            ui.modelling_dialog = None;
            ui.open_modelling_dialog(kind, &rpc);
            assert!(ui.modelling_dialog.is_none(), "view only");
        }
    }

    #[test]
    fn sketches_and_planes_are_picked_in_the_tree() {
        let (mut ui, _, rpc) = studio();
        let sketch = ui.snapshot.features[0].clone();
        let mut pick = |kind: Kind, slot: usize, node: &FeatureNode| {
            ui.open_modelling_dialog(kind, &rpc);
            let mut d = ui.modelling_dialog.take().unwrap();
            d.slot = slot;
            (d.click_in_tree(node, &rpc), d)
        };
        let (took, d) = pick(Kind::Loft, 0, &sketch);
        assert!(took && matches!(&d.feature, FeatureNode::Loft(l) if l.sections == [LoftSection::Sketch { sketch_id: 5, region: None }]));
        let (took, d) = pick(Kind::Frame, 0, &sketch);
        assert!(took && matches!(&d.feature, FeatureNode::Frame(f) if f.paths == [CurveSet { sketch_id: 5, ..Default::default() }]));
        // Two lines: which one is the axis? None of them closes a shape for a plate.
        assert!(!pick(Kind::SurfaceRevolve, 1, &sketch).0 && !pick(Kind::SheetBase, 0, &sketch).0);
        let (took, mut d) = pick(Kind::Split, 1, &sketch);
        assert!(!took && d.click_datum_plane(DatumPlane::Right, &rpc));
        assert!(matches!(&d.feature, FeatureNode::Surface(SurfaceData { op: SurfaceOp::Cut { tool: CutTool::Plane(SketchPlaneRef::Datum(DatumPlane::Right)), .. }, .. })));
        let plane = FeatureNode::Plane(inventia_protocol::PlaneData::new_offset(20, "P".into(), SketchPlaneRef::Datum(DatumPlane::Top), 5.0));
        assert!(pick(Kind::Split, 1, &plane).0);
    }

    #[test]
    fn a_shell_takes_faces_or_a_whole_part() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::Shell, &rpc);
        click(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        let shell = |ui: &ClientUiState| match feature(ui) {
            FeatureNode::Body(BodyData { op: BodyOp::Shell { part_id, faces, .. }, .. }) => (*part_id, faces.len()),
            f => panic!("{f:?}"),
        };
        assert_eq!(shell(&ui), (1, 1));
        assert_eq!(ui.modelling_dialog.as_ref().unwrap().picked().0, vec![(1, 7)], "lit up in the view");
        click(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        assert_eq!(shell(&ui), (1, 0), "closed all around");
        assert!(matches!(create(&mut ui, &rpc, "Create"), FeatureNode::Body(_)));
    }

    /// Parts come from the view, features from the tree, the direction from an edge.
    #[test]
    fn a_pattern_takes_parts_features_and_a_direction() {
        let (mut ui, mut cam, rpc) = studio();
        ui.open_modelling_dialog(Kind::LinearPattern, &rpc);
        click(&mut ui, &mut cam, &rpc, [5.0, 5.0, 0.0]);
        let hole = Kind::Hole.new_feature(&[]);
        let sketch = ui.snapshot.features[0].clone();
        let d = ui.modelling_dialog.as_mut().unwrap();
        d.slot = 1;
        let mut hole = hole;
        hole.set_id(9);
        assert!(d.click_in_tree(&hole, &rpc) && !d.click_in_tree(&sketch, &rpc));
        d.slot = 2;
        click(&mut ui, &mut cam, &rpc, [5.0, 0.0, 0.0]);
        let FeatureNode::Body(BodyData { op: BodyOp::Linear { parts, features, axis: RevolveAxis::Custom { dir, .. }, .. }, .. }) = feature(&ui) else { panic!("{:?}", feature(&ui)) };
        assert_eq!((parts.as_slice(), features.as_slice(), dir.map(f64::abs)), ([1].as_slice(), [9].as_slice(), [1.0, 0.0, 0.0]));
    }

    #[test]
    fn a_dialog_moves_along_when_the_tree_gets_wider() {
        let (mut ui, _, rpc) = studio();
        ui.open_modelling_dialog(Kind::Loft, &rpc);
        let mut h = UiHarness::new();
        let mut x = Vec::new();
        for left in [245.0, 300.0] {
            for _ in 0..2 {
                h.settle(|ctx| {
                    crate::widgets::set_dialog_area(ctx, egui::Rect::from_min_max(egui::pos2(left, 60.0), egui::pos2(1280.0, 800.0)));
                    draw(ctx, &mut ui, &rpc);
                });
            }
            x.push(h.find_exact("New").unwrap().left());
        }
        assert_eq!(x[1] - x[0], 55.0);
    }

    #[test]
    fn a_dialog_is_back_in_its_place_after_the_window_was_tiny() {
        let (mut ui, _, rpc) = studio();
        ui.open_modelling_dialog(Kind::Loft, &rpc);
        let mut h = UiHarness::new();
        let mut draw_it = |ctx: &egui::Context| draw(ctx, &mut ui, &rpc);
        h.settle(&mut draw_it);
        let before = h.find_exact("New").unwrap();
        h.resize(120.0, 80.0);
        h.settle(&mut draw_it);
        h.resize(1280.0, 800.0);
        h.settle(&mut draw_it);
        assert_eq!(h.find_exact("New").unwrap().min, before.min);
    }

    #[test]
    fn the_cut_list_counts_equal_pieces() {
        let (mut ui, ..) = studio();
        for id in 2..5 {
            let mut p = ui.snapshot.parts[0].clone();
            p.part_id = id;
            p.info.beam = Some(inventia_protocol::BeamInfo { profile: "Square tube 40x40x3".into(), length_mm: if id == 4 { 300.0 } else { 540.0 }, end_angles_deg: [45.0, 0.0], dir: [1.0, 0.0, 0.0] });
            ui.snapshot.parts.push(p);
        }
        ui.cut_list_open = true;
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_cut_list(ctx, &mut ui));
        assert!(h.has_text("540.0 mm") && h.has_text("1.38 m in total"));
        let text = cut_list_text(&inventia_protocol::cut_list(&ui.snapshot.parts));
        assert_eq!(text.lines().nth(1), Some("2\tSquare tube 40x40x3\t540.0\t45.0\t0.0"));
    }
}
