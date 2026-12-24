//! A circle extruded both ways leaves no seam circle at the sketch plane.

use inventia_kernel::{OcctKernel, refresh_sketch_loops};
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureId, FeatureNode, PartBody, SketchData,
    SketchPlaneRef,
};

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode) -> ExtrudeData {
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
        symmetric: false,
        mode,
        target_parts: Vec::new(),
        merge_all: true,
    }
}

/// Concentric circles (curve ids 1, 2, ...) around `center` on `plane`.
fn circles_sketch(id: FeatureId, plane: DatumPlane, center: DVec2, radii: &[f64]) -> SketchData {
    let mut s = SketchData::new(id, format!("Circles {id}"), SketchPlaneRef::Datum(plane));
    s.points = vec![center];
    s.curves = radii
        .iter()
        .enumerate()
        .map(|(i, &r)| SketchCurve::Circle { id: i as u32 + 1, center_idx: 0, radius_mm: r })
        .collect();
    s.next_curve_id_counter = radii.len() as u32 + 1;
    refresh_sketch_loops(&mut s);
    s
}

fn rebuild(features: &mut Vec<FeatureNode>) -> DocumentSnapshot {
    let snap = OcctKernel::default().rebuild_with_variables(features, None, &[]);
    assert!(snap.last_error.is_none(), "rebuild error: {:?}", snap.last_error);
    snap
}

fn cylinder_faces(p: &PartBody) -> Vec<(FaceId, f64)> {
    p.mesh
        .faces
        .iter()
        .filter_map(|f| match f.kind {
            FaceSurfaceKind::Cylinder { radius_mm, .. } => Some((f.face_id, radius_mm)),
            _ => None,
        })
        .collect()
}

fn cap_at(p: &PartBody, z: f64) -> Option<FaceId> {
    p.mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { origin, normal } if normal.z.abs() > 0.99 && (origin.z - z).abs() < 1e-6))
        .map(|f| f.face_id)
}

/// The same r = 10 circle extruded +10 (New) and then -10 (Add) is one plain cylinder:
/// one side face, two caps, and no circular edge left at the sketch plane. Faces of the first
/// extrude keep their ids.
#[test]
fn circle_extruded_both_ways_has_no_seam_at_the_sketch_plane() {
    let sketch = circles_sketch(1, DatumPlane::Top, DVec2::ZERO, &[10.0]);
    let mut one = vec![FeatureNode::Sketch(sketch.clone()), FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New))];
    let before = rebuild(&mut one);
    let mut two = one.clone();
    two.push(FeatureNode::Extrude(extrude(3, 1, -10.0, ExtrudeMode::Add)));
    let after = rebuild(&mut two);

    assert_eq!(after.parts.len(), 1);
    let p = &after.parts[0];
    assert_eq!(
        p.mesh.faces.len(),
        3,
        "1 cylinder + 2 caps, got {:?}",
        p.mesh.faces.iter().map(|f| f.kind).collect::<Vec<_>>()
    );
    let cyl = cylinder_faces(p);
    assert_eq!(cyl.len(), 1, "one cylindrical side face");
    assert!(cap_at(p, 10.0).is_some() && cap_at(p, -10.0).is_some(), "caps at z = +10 and z = -10");
    let seam = p
        .mesh
        .edges
        .iter()
        .filter(|e| e.points_mm.len() > 2 && e.points_mm.iter().all(|q| q[2].abs() < 1e-3))
        .count();
    assert_eq!(seam, 0, "no circular edge at the sketch plane");
    let vol = p.mass_props.volume_mm3;
    let expected = std::f64::consts::PI * 100.0 * 20.0;
    assert!((vol - expected).abs() / expected < 1e-6, "volume {vol} != {expected}");

    // Persistent ids: the side face and the top cap of the first extrude keep theirs.
    let b = &before.parts[0];
    assert_eq!(cylinder_faces(b)[0].0, cyl[0].0, "the side face keeps its id");
    assert_eq!(cap_at(b, 10.0), cap_at(p, 10.0), "the top cap keeps its id");
}

