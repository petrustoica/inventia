//! Selecting nested rings never fills an unselected inner disc (extrude and revolve).

use inventia_kernel::{OcctKernel, refresh_sketch_loops};
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureId, FeatureNode, PartBody, RegionRef,
    RevolveAxis, RevolveData, SketchData, SketchPlaneRef,
};

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode, regions: Vec<RegionRef>) -> ExtrudeData {
    ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: regions,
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

/// Index of the region whose outer loop has radius `outer` around `center`.
fn region_with_outer(s: &SketchData, center: DVec2, outer: f64) -> u32 {
    s.regions
        .iter()
        .find(|r| r.outer_ccw.iter().all(|p| ((*p - center).length() - outer).abs() < 0.05))
        .unwrap_or_else(|| panic!("no region with outer radius {outer}"))
        .index
}

/// Three concentric circles r = 10 / 20 / 30; selecting the rings 20..30 and 10..20 makes
/// an annulus r = 10..30. The unselected inner disc is not filled.
#[test]
fn selecting_two_nested_rings_leaves_the_inner_disc_open() {
    let sketch = circles_sketch(1, DatumPlane::Top, DVec2::ZERO, &[10.0, 20.0, 30.0]);
    assert_eq!(sketch.regions.len(), 3, "disc + two rings");
    let rings = vec![
        RegionRef { sketch_id: 1, region_index: region_with_outer(&sketch, DVec2::ZERO, 30.0), pin: Default::default() },
        RegionRef { sketch_id: 1, region_index: region_with_outer(&sketch, DVec2::ZERO, 20.0), pin: Default::default() },
    ];
    // Both selection orders.
    for regions in [rings.clone(), rings.iter().rev().copied().collect()] {
        let h = 10.0;
        let mut features = vec![FeatureNode::Sketch(sketch.clone()), FeatureNode::Extrude(extrude(2, 1, h, ExtrudeMode::New, regions))];
        let snap = rebuild(&mut features);
        assert_eq!(snap.parts.len(), 1);
        let p = &snap.parts[0];
        let vol = p.mass_props.volume_mm3;
        let expected = std::f64::consts::PI * (30.0_f64.powi(2) - 10.0_f64.powi(2)) * h;
        assert!((vol - expected).abs() / expected < 1e-6, "annulus volume {vol} != {expected}");
        let mut radii: Vec<f64> = cylinder_faces(p).iter().map(|c| c.1).collect();
        radii.sort_by(f64::total_cmp);
        assert_eq!(radii.len(), 2, "inner and outer wall only, got {radii:?}");
        assert!((radii[0] - 10.0).abs() < 1e-6 && (radii[1] - 30.0).abs() < 1e-6, "walls at r = 10 and 30: {radii:?}");
    }
}

/// Revolve: the same two rings (centred 50 mm off the axis) revolve to a hollow torus
/// shell; volume by Pappus = 2 pi R * pi (30^2 - 10^2).
#[test]
fn revolving_two_nested_rings_leaves_the_inner_disc_open() {
    let c = DVec2::new(50.0, 0.0);
    let sketch = circles_sketch(1, DatumPlane::Front, c, &[10.0, 20.0, 30.0]);
    let regions = vec![
        RegionRef { sketch_id: 1, region_index: region_with_outer(&sketch, c, 30.0), pin: Default::default() },
        RegionRef { sketch_id: 1, region_index: region_with_outer(&sketch, c, 20.0), pin: Default::default() },
    ];
    let rev = RevolveData {
        id: 2,
        name: "Revolve 2".into(),
        sketch_id: 1,
        selected_regions: regions,
        axis: RevolveAxis::SketchV,
        angle_deg: 360.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let mut features = vec![FeatureNode::Sketch(sketch), FeatureNode::Revolve(rev)];
    let snap = rebuild(&mut features);
    assert_eq!(snap.parts.len(), 1);
    let vol = snap.parts[0].mass_props.volume_mm3;
    let pi = std::f64::consts::PI;
    let expected = 2.0 * pi * 50.0 * pi * (30.0_f64.powi(2) - 10.0_f64.powi(2));
    assert!((vol - expected).abs() / expected < 1e-6, "revolved volume {vol} != {expected}");
}
