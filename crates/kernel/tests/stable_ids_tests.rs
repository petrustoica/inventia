//! Persistent face / edge ids. Moving a hole keeps its ids, unrelated faces keep theirs,
//! adding geometry does not renumber existing faces, and rebuilds are deterministic.

use std::collections::BTreeMap;

use inventia_kernel::OcctKernel;
use inventia_math::{DVec2, DVec3, DatumPlane, DimensionKind, SketchConstraint, SketchCurve, StudioVariable};
use inventia_protocol::{
    ChamferData, ChamferMode, DocumentSnapshot, EdgeRef, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureId, FeatureNode, PartBody,
    SketchData, SketchPlaneRef,
};

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, symmetric: bool, mode: ExtrudeMode) -> ExtrudeData {
    ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric,
        mode,
        target_parts: Vec::new(),
        merge_all: true,
    }
}

/// 60 x 40 plate (sketch lines 1..=4), 10 mm thick.
fn plate_sketch() -> SketchData {
    let mut s = SketchData::new(1, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(0.0, 0.0), DVec2::new(60.0, 0.0), DVec2::new(60.0, 40.0), DVec2::new(0.0, 40.0)];
    s.curves = (0..4u32)
        .map(|i| SketchCurve::Line { id: i + 1, start_idx: i as usize, end_idx: ((i + 1) % 4) as usize })
        .collect();
    s.constraints = (0..4).map(|i| SketchConstraint::FixPoint { pt_idx: i, target_uv: s.points[i] }).collect();
    s.next_curve_id_counter = 5;
    s.recompute_loops();
    s
}

/// Hole sketch: circle 1 (r = 4) whose centre is placed by the dimensions `hx` (horizontal, from
/// the fixed origin point) and 20 mm (vertical). `extra` adds an unrelated r = 3 hole (circle 2).
fn hole_sketch(hx_guess: f64, extra: bool) -> SketchData {
    let mut s = SketchData::new(3, "Holes".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::ZERO, DVec2::new(hx_guess, 20.0)];
    s.curves = vec![SketchCurve::Circle { id: 1, center_idx: 1, radius_mm: 4.0 }];
    s.constraints = vec![
        SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
        SketchConstraint::Dimension {
            id: 100,
            kind: DimensionKind::Horizontal { p0: 0, p1: 1 },
            value_mm: hx_guess,
            label_pos_uv: DVec2::ZERO,
            driven: false,
            tolerance: None,
            expression: Some("hx".into()),
        },
        SketchConstraint::Dimension {
            id: 101,
            kind: DimensionKind::Vertical { p0: 0, p1: 1 },
            value_mm: 20.0,
            label_pos_uv: DVec2::ZERO,
            driven: false,
            tolerance: None,
            expression: Some("20".into()),
        },
    ];
    if extra {
        s.points.push(DVec2::new(48.0, 10.0));
        s.curves.push(SketchCurve::Circle { id: 2, center_idx: 2, radius_mm: 3.0 });
        s.constraints.push(SketchConstraint::FixPoint { pt_idx: 2, target_uv: DVec2::new(48.0, 10.0) });
    }
    s.next_curve_id_counter = 3;
    s.recompute_loops();
    s
}

fn build(hx: f64, extra_hole: bool) -> DocumentSnapshot {
    build_with(hx, extra_hole, Vec::new())
}

fn build_with(hx: f64, extra_hole: bool, tail: Vec<FeatureNode>) -> DocumentSnapshot {
    let mut features = vec![
        FeatureNode::Sketch(plate_sketch()),
        FeatureNode::Extrude(extrude(2, 1, 10.0, false, ExtrudeMode::New)),
        // The hole sketch starts from a stale centre: the `hx` dimension moves it.
        FeatureNode::Sketch(hole_sketch(20.0, extra_hole)),
        FeatureNode::Extrude(extrude(4, 3, 30.0, true, ExtrudeMode::Remove)),
    ];
    features.extend(tail);
    let vars = vec![StudioVariable { name: "hx".into(), expression: format!("{hx}"), value_mm: hx, is_angle: false, configurable: false }];
    let snap = OcctKernel::default().rebuild_with_variables(&mut features, None, &vars);
    assert!(snap.last_error.is_none(), "rebuild error: {:?}", snap.last_error);
    assert_eq!(snap.parts.len(), 1);
    snap
}

fn part(snap: &DocumentSnapshot) -> &PartBody {
    &snap.parts[0]
}

/// Planar faces keyed by (outward normal, plane offset), rounded: independent of where holes are.
fn planar_face_ids(p: &PartBody) -> BTreeMap<(i64, i64, i64, i64), FaceId> {
    let r = |v: f64| (v * 100.0).round() as i64;
    p.mesh
        .faces
        .iter()
        .filter_map(|f| match f.kind {
            FaceSurfaceKind::Plane { origin, normal } => Some(((r(normal.x), r(normal.y), r(normal.z), r(origin.dot(normal))), f.face_id)),
            _ => None,
        })
        .collect()
}

/// The cylinder face of the hole with `radius` and its axis position.
fn hole_face(p: &PartBody, radius: f64) -> (FaceId, DVec3) {
    let found: Vec<_> = p
        .mesh
        .faces
        .iter()
        .filter_map(|f| match f.kind {
            FaceSurfaceKind::Cylinder { axis_origin, radius_mm, .. } if (radius_mm - radius).abs() < 1e-6 => Some((f.face_id, axis_origin)),
            _ => None,
        })
        .collect();
    assert_eq!(found.len(), 1, "exactly one r={radius} hole face");
    found[0]
}

/// Rim edges of the hole whose axis is at `center` (x, y): (edge id, z) sorted by z.
fn rim_edges(p: &PartBody, center: DVec2, radius: f64) -> Vec<(u32, i64)> {
    let mut rims: Vec<(u32, i64)> = p
        .mesh
        .edges
        .iter()
        .filter(|e| {
            e.points_mm.len() > 4
                && e.points_mm.iter().all(|q| ((DVec2::new(q[0] as f64, q[1] as f64) - center).length() - radius).abs() < 1e-3)
        })
        .map(|e| (e.edge_id, e.points_mm[0][2].round() as i64))
        .collect();
    rims.sort_by_key(|r| r.1);
    rims
}

#[test]
fn moving_a_hole_keeps_its_face_and_edge_ids() {
    let before = build(15.0, false);
    let after = build(35.0, false);
    let (pb, pa) = (part(&before), part(&after));

    let (hole_b, axis_b) = hole_face(pb, 4.0);
    let (hole_a, axis_a) = hole_face(pa, 4.0);
    assert!((axis_b.x - 15.0).abs() < 1e-6 && (axis_a.x - 35.0).abs() < 1e-6, "the dimension moved the hole");
    assert_eq!(hole_b, hole_a, "the moved hole keeps its cylinder face id");

    let rims_b = rim_edges(pb, DVec2::new(15.0, 20.0), 4.0);
    let rims_a = rim_edges(pa, DVec2::new(35.0, 20.0), 4.0);
    assert_eq!(rims_b.len(), 2, "top and bottom rim");
    assert_eq!(rims_b, rims_a, "the moved hole keeps its rim edge ids");

    let planes_b = planar_face_ids(pb);
    assert_eq!(planes_b.len(), 6);
    assert_eq!(planes_b, planar_face_ids(pa), "unrelated faces keep their ids");

    // Every other edge (the 12 plate edges) keeps its id too.
    let mut other_b: Vec<u32> = pb.mesh.edges.iter().map(|e| e.edge_id).filter(|id| !rims_b.iter().any(|r| r.0 == *id)).collect();
    let mut other_a: Vec<u32> = pa.mesh.edges.iter().map(|e| e.edge_id).filter(|id| !rims_a.iter().any(|r| r.0 == *id)).collect();
    other_b.sort_unstable();
    other_a.sort_unstable();
    assert_eq!(other_b.len(), 12);
    assert_eq!(other_b, other_a);
}

#[test]
fn adding_an_unrelated_hole_does_not_renumber_existing_faces() {
    let one = build(15.0, false);
    let two = build(15.0, true);
    let (p1, p2) = (part(&one), part(&two));
    assert_eq!(planar_face_ids(p1), planar_face_ids(p2), "plate faces keep their ids");
    assert_eq!(hole_face(p1, 4.0).0, hole_face(p2, 4.0).0, "the first hole keeps its face id");
    let c = DVec2::new(15.0, 20.0);
    assert_eq!(rim_edges(p1, c, 4.0), rim_edges(p2, c, 4.0), "the first hole keeps its rim edge ids");
    let (new_hole, _) = hole_face(p2, 3.0);
    assert!(p1.mesh.faces.iter().all(|f| f.face_id != new_hole), "the new hole takes a fresh id");
}

#[test]
fn rebuilding_twice_gives_identical_ids() {
    let ids = |s: &DocumentSnapshot| {
        let p = part(s);
        let faces: Vec<_> = p.mesh.faces.iter().map(|f| (f.face_id, (f.area_mm2 * 100.0).round() as i64)).collect();
        let edges: Vec<_> = p.mesh.edges.iter().map(|e| (e.edge_id, e.points_mm.len())).collect();
        (faces, edges, p.mesh.vertex_face_ids.clone())
    };
    let a = build(15.0, true);
    let b = build(15.0, true);
    assert_eq!(ids(&a), ids(&b));
    // Ids are unique within the part.
    let (faces, edges, _) = ids(&a);
    let mut f: Vec<_> = faces.iter().map(|x| x.0).collect();
    let mut e: Vec<_> = edges.iter().map(|x| x.0).collect();
    f.dedup();
    e.dedup();
    assert_eq!(f.len(), faces.len());
    assert_eq!(e.len(), edges.len());
}

/// A downstream reference repairs itself: a chamfer recorded on the hole's top rim (edge id and a
/// now-stale midpoint) follows the hole when its dimension moves it.
#[test]
fn chamfer_on_a_moved_hole_rim_follows_the_hole() {
    let before = build(15.0, false);
    let rims = rim_edges(part(&before), DVec2::new(15.0, 20.0), 4.0);
    let (top_rim, z) = rims[1];
    assert_eq!(z, 10);
    let edge = EdgeRef { part_id: 1, edge_id: top_rim, local_edge_index: top_rim % 10_000, midpoint_mm: [11.0, 20.0, 10.0], pin: Default::default() };
    let chamfer = FeatureNode::Chamfer(ChamferData {
        id: 5,
        name: "Chamfer 5".into(),
        edges: vec![edge],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 1.0,
        dist2_mm: 1.0,
        flip_direction: false,
    });
    let after = build_with(35.0, false, vec![chamfer]);
    let p = part(&after);
    let cones: Vec<FaceId> = p.mesh.faces.iter().filter(|f| matches!(f.kind, FaceSurfaceKind::Other)).map(|f| f.face_id).collect();
    assert_eq!(cones.len(), 1, "one chamfer face");
    let (mut sum, mut n) = (DVec3::ZERO, 0.0);
    for (pos, fid) in p.mesh.positions_mm.iter().zip(&p.mesh.vertex_face_ids) {
        if *fid == cones[0] {
            sum += DVec3::new(pos[0] as f64, pos[1] as f64, pos[2] as f64);
            n += 1.0;
        }
    }
    let c = sum / n;
    assert!((c.x - 35.0).abs() < 0.5 && (c.y - 20.0).abs() < 0.5 && c.z > 9.0, "chamfer sits on the moved rim, centroid {c:?}");
}
