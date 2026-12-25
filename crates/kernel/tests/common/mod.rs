// Shared by the feature tests: small sketches and one-line rebuilds.
#![allow(dead_code)]

use inventia_kernel::OcctKernel;
use inventia_math::{DVec2, DatumPlane, PlaneFrame3, SketchCurve};
use inventia_protocol::*;

pub fn plane_at(z: f64) -> SketchPlaneRef {
    let frame = PlaneFrame3 { origin: glam::DVec3::new(0.0, 0.0, z), ..PlaneFrame3::from_datum(DatumPlane::Top) };
    SketchPlaneRef::CustomPlane { plane_id: 0, frame }
}

/// Lines through `pts` (closed or open) with curve ids from 1.
pub fn lines(id: FeatureId, plane: SketchPlaneRef, pts: &[[f64; 2]], closed: bool) -> SketchData {
    let mut s = SketchData::new(id, format!("Sketch {id}"), plane);
    s.points = pts.iter().map(|p| DVec2::from_array(*p)).collect();
    let n = pts.len();
    s.curves = (0..if closed { n } else { n - 1 }).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % n }).collect();
    s.recompute_loops();
    s
}

pub fn rect(id: FeatureId, plane: SketchPlaneRef, w: f64, h: f64) -> SketchData {
    lines(id, plane, &[[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]], true)
}

pub fn circle(id: FeatureId, plane: SketchPlaneRef, c: [f64; 2], r: f64) -> SketchData {
    let mut s = SketchData::new(id, format!("Sketch {id}"), plane);
    s.points = vec![DVec2::from_array(c)];
    s.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: r }];
    s.recompute_loops();
    s
}

pub fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode) -> ExtrudeData {
    ExtrudeData {
        id, name: format!("Extrude {id}"), sketch_id, selected_regions: vec![], selected_faces: vec![], depth_mm, symmetric: false, mode,
        target_parts: vec![], merge_all: true, offset_mm: 0.0, depth_expr: None, offset_expr: None,
    }
}

pub fn curves(sketch_id: FeatureId) -> CurveSet {
    CurveSet { sketch_id, ..Default::default() }
}

pub fn surface(id: FeatureId, op: SurfaceOp) -> FeatureNode {
    FeatureNode::Surface(SurfaceData { id, name: format!("Surface {id}"), op })
}

pub struct Doc {
    pub kernel: OcctKernel,
    pub features: Vec<FeatureNode>,
}

impl Doc {
    pub fn new(features: Vec<FeatureNode>) -> Self {
        Self { kernel: OcctKernel::default(), features }
    }
    pub fn build(&mut self) -> DocumentSnapshot {
        self.kernel.rebuild_with_variables(&mut self.features, None, &[])
    }
    /// Builds without any complaint.
    pub fn ok(&mut self) -> Vec<PartBody> {
        let s = self.build();
        assert_eq!(s.last_error, None);
        s.parts
    }
    pub fn sketch(&mut self, id: FeatureId) -> &mut SketchData {
        self.features.iter_mut().find_map(|f| if let FeatureNode::Sketch(s) = f { (s.id == id).then_some(s) } else { None }).unwrap()
    }
}

pub fn ok(features: Vec<FeatureNode>) -> Vec<PartBody> {
    Doc::new(features).ok()
}

pub fn error(features: Vec<FeatureNode>) -> String {
    Doc::new(features).build().last_error.expect("an error")
}

pub fn near(a: f64, b: f64, rel: f64) {
    assert!((a - b).abs() <= rel * b.abs().max(1.0), "{a} is not {b}");
}

pub fn size(p: &PartBody) -> [f64; 3] {
    let b = p.mesh.bounds.unwrap();
    [b.max.x - b.min.x, b.max.y - b.min.y, b.max.z - b.min.z].map(f64::from)
}

/// The straight or round edge whose drawn points all satisfy `f`.
pub fn edge(p: &PartBody, f: impl Fn([f32; 3]) -> bool) -> EdgeRef {
    let hits: Vec<_> = p.mesh.edges.iter().filter(|e| e.points_mm.iter().all(|q| f(*q))).collect();
    assert_eq!(hits.len(), 1, "one edge");
    let pts = &hits[0].points_mm;
    let mid: Vec<f64> = (0..3).map(|k| f64::from(pts[0][k] + pts[pts.len() - 1][k]) * 0.5).collect();
    EdgeRef { part_id: p.part_id, edge_id: hits[0].edge_id, local_edge_index: hits[0].local_edge_index, midpoint_mm: [mid[0], mid[1], mid[2]], pin: Default::default() }
}

/// The flat face with outward normal `n` furthest along it.
pub fn face(p: &PartBody, n: [f64; 3]) -> FaceRef {
    let n = glam::DVec3::from_array(n);
    let (_, id, o) = p
        .mesh
        .faces
        .iter()
        .filter_map(|f| match f.kind {
            FaceSurfaceKind::Plane { origin, normal } if normal.dot(n) > 0.999 => Some((origin.dot(n), f.face_id, origin)),
            _ => None,
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .expect("a face");
    FaceRef { part_id: p.part_id, face_id: id, centroid_mm: o.to_array(), normal: n.to_array(), pin: Default::default() }
}
