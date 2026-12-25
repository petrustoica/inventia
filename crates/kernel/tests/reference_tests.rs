//! References stay on their geometry when something upstream changes: sketch regions, edges,
//! faces and sketch planes. What is gone is reported, never swapped for something else.

mod common;
use common::*;
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::*;

const TOP: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Top);

fn add_circle(s: &mut SketchData, c: [f64; 2], r: f64) {
    s.points.push(DVec2::from_array(c));
    let id = s.alloc_curve_id();
    s.curves.push(SketchCurve::Circle { id, center_idx: s.points.len() - 1, radius_mm: r });
    s.recompute_loops();
}

fn region_at(s: &SketchData, p: [f64; 2]) -> RegionRef {
    let p = DVec2::from_array(p);
    let r = s.regions.iter().find(|r| inventia_math::point_in_polygon(p, &r.outer_ccw) && !r.holes_ccw.iter().any(|h| inventia_math::point_in_polygon(p, h)));
    RegionRef::new(s.id, r.expect("a region there").index)
}

/// Two separate circles; the small one (area 78.5) is extruded.
fn two_circles() -> Doc {
    let mut s = circle(1, TOP, [0.0, 0.0], 10.0);
    add_circle(&mut s, [50.0, 0.0], 5.0);
    let mut e = extrude(2, 1, 10.0, ExtrudeMode::New);
    e.selected_regions = vec![region_at(&s, [50.0, 0.0])];
    Doc::new(vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e)])
}

fn volume(p: &[PartBody]) -> f64 {
    p.iter().map(|p| p.mass_props.volume_mm3).sum()
}

#[test]
fn an_extrude_keeps_its_region_when_others_change_places() {
    let mut d = two_circles();
    near(volume(&d.ok()), 250.0 * std::f64::consts::PI, 1e-3);
    // The big circle shrinks below the small one: regions are numbered by size, so they swap.
    if let SketchCurve::Circle { radius_mm, .. } = &mut d.sketch(1).curves[0] {
        *radius_mm = 2.0;
    }
    let p = d.ok();
    near(volume(&p), 250.0 * std::f64::consts::PI, 1e-3);
    near(p[0].mass_props.center_of_mass_mm[0], 50.0, 1e-3);
    // A third one appears, larger than both.
    add_circle(d.sketch(1), [200.0, 0.0], 40.0);
    near(d.ok()[0].mass_props.center_of_mass_mm[0], 50.0, 1e-3);
}

#[test]
fn a_region_whose_circle_is_deleted_is_reported() {
    let mut d = two_circles();
    d.ok();
    d.sketch(1).curves.remove(1);
    d.sketch(1).recompute_loops();
    let s = d.build();
    assert!(s.parts.is_empty(), "the other circle is not taken instead");
    assert!(s.last_error.unwrap().contains("no longer exists"));
}

#[test]
fn a_region_split_by_a_new_line_stays_whole() {
    let mut e = extrude(2, 1, 10.0, ExtrudeMode::New);
    e.selected_regions = vec![RegionRef::new(1, 0)];
    let mut d = Doc::new(vec![FeatureNode::Sketch(rect(1, TOP, 40.0, 20.0)), FeatureNode::Extrude(e)]);
    near(volume(&d.ok()), 8000.0, 1e-6);
    let s = d.sketch(1);
    s.points.extend([DVec2::new(10.0, 0.0), DVec2::new(10.0, 20.0)]);
    s.curves.push(SketchCurve::Line { id: 9, start_idx: 4, end_idx: 5 });
    near(volume(&d.ok()), 8000.0, 1e-6);
}

/// 60 x 40 x 10 plate with a fillet on its top edge at y = 0.
fn filleted_plate() -> Doc {
    let mut d = Doc::new(vec![FeatureNode::Sketch(rect(1, TOP, 60.0, 40.0)), FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New))]);
    let e = edge(&d.ok()[0], |p| p[1].abs() < 1e-3 && (p[2] - 10.0).abs() < 1e-3);
    d.features.push(FeatureNode::Fillet(FilletData { id: 9, name: "Fillet 1".into(), edges: vec![e], radius_mm: 2.0 }));
    d
}

/// Material a 2 mm fillet takes off per mm of edge.
const OFF: f64 = 4.0 - std::f64::consts::PI;

#[test]
fn a_fillet_covers_every_piece_of_an_edge_that_was_cut_in_two() {
    let mut d = filleted_plate();
    near(volume(&d.ok()), 24000.0 - 60.0 * OFF, 1e-6);
    // A 10 mm notch through the middle of that edge, before the fillet.
    let notch = lines(3, TOP, &[[25.0, -5.0], [35.0, -5.0], [35.0, 10.0], [25.0, 10.0]], true);
    d.features.insert(2, FeatureNode::Sketch(notch));
    d.features.insert(3, FeatureNode::Extrude(extrude(4, 3, 30.0, ExtrudeMode::Remove)));
    near(volume(&d.ok()), 24000.0 - 1000.0 - 50.0 * OFF, 1e-6);
    // And back.
    d.features.drain(2..4);
    near(volume(&d.ok()), 24000.0 - 60.0 * OFF, 1e-6);
}

#[test]
fn a_fillet_follows_its_edge_into_the_part_it_was_joined_to() {
    // A second box far from the plate gets the fillet, then is joined to the plate by a bridge
    // inserted before the fillet: the box is not a part of its own any more.
    let mut d = Doc::new(vec![
        FeatureNode::Sketch(rect(1, TOP, 60.0, 40.0)),
        FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New)),
        FeatureNode::Sketch(lines(3, TOP, &[[80.0, 0.0], [100.0, 0.0], [100.0, 40.0], [80.0, 40.0]], true)),
        FeatureNode::Extrude(extrude(4, 3, 10.0, ExtrudeMode::New)),
    ]);
    let parts = d.ok();
    let e = edge(&parts[1], |p| (p[0] - 100.0).abs() < 1e-3 && (p[2] - 10.0).abs() < 1e-3);
    d.features.push(FeatureNode::Fillet(FilletData { id: 9, name: "Fillet 1".into(), edges: vec![e], radius_mm: 2.0 }));
    near(volume(&d.ok()), 32000.0 - 40.0 * OFF, 1e-6);
    d.features.insert(4, FeatureNode::Sketch(lines(5, TOP, &[[50.0, 10.0], [90.0, 10.0], [90.0, 20.0], [50.0, 20.0]], true)));
    d.features.insert(5, FeatureNode::Extrude(extrude(6, 5, 5.0, ExtrudeMode::Add)));
    let p = d.ok();
    assert_eq!(p.len(), 1);
    near(volume(&p), 32000.0 + 1000.0 - 40.0 * OFF, 1e-6);
}

#[test]
fn an_edge_that_is_gone_is_reported_and_comes_back() {
    let mut d = filleted_plate();
    d.ok();
    // The strip with the edge is cut off.
    d.features.insert(2, FeatureNode::Sketch(lines(3, TOP, &[[-5.0, -5.0], [65.0, -5.0], [65.0, 5.0], [-5.0, 5.0]], true)));
    d.features.insert(3, FeatureNode::Extrude(extrude(4, 3, 30.0, ExtrudeMode::Remove)));
    let s = d.build();
    assert!(s.last_error.unwrap().contains("exist"), "reported");
    near(volume(&s.parts), 60.0 * 35.0 * 10.0, 1e-6);
    d.features.drain(2..4);
    near(volume(&d.ok()), 24000.0 - 60.0 * OFF, 1e-6);
}

fn plane_of(d: &mut Doc, id: FeatureId) -> inventia_math::PlaneFrame3 {
    d.sketch(id).plane.frame()
}

#[test]
fn a_sketch_on_a_face_follows_it_and_never_jumps_to_another() {
    // Two steps: the sketch sits on the lower one.
    let mut d = Doc::new(vec![
        FeatureNode::Sketch(rect(1, TOP, 40.0, 40.0)),
        FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New)),
        FeatureNode::Sketch(lines(3, TOP, &[[30.0, 0.0], [40.0, 0.0], [40.0, 40.0], [30.0, 40.0]], true)),
        FeatureNode::Extrude(extrude(4, 3, 25.0, ExtrudeMode::Add)),
    ]);
    let p = d.ok();
    let low = p[0].mesh.faces.iter().find(|f| matches!(f.kind, FaceSurfaceKind::Plane { origin, normal } if normal.z > 0.9 && (origin.z - 10.0).abs() < 1e-6)).unwrap();
    let FaceSurfaceKind::Plane { origin, normal } = low.kind else { unreachable!() };
    let on = SketchPlaneRef::PlanarFace { source_face_id: low.face_id, frame: inventia_math::PlaneFrame3::from_origin_normal(origin, normal), pin: Default::default() };
    d.features.push(FeatureNode::Sketch(circle(5, on, [0.0, 0.0], 3.0)));
    d.ok();
    let set_depth = |d: &mut Doc, mm: f64| if let FeatureNode::Extrude(e) = &mut d.features[1] { e.depth_mm = mm };
    set_depth(&mut d, 16.0);
    d.ok();
    near(plane_of(&mut d, 5).origin.z, 16.0, 1e-9);
    // Without the lower step there is only the top of the other box, 25 up.
    let step = d.features.remove(1);
    let s = d.build();
    assert!(s.last_error.unwrap().contains("the face it sits on no longer exists"));
    near(plane_of(&mut d, 5).origin.z, 16.0, 1e-9);
    d.features.insert(1, step);
    set_depth(&mut d, 12.0);
    d.ok();
    near(plane_of(&mut d, 5).origin.z, 12.0, 1e-9);
}

#[test]
fn a_mirror_about_a_face_follows_the_face() {
    let mut d = Doc::new(vec![FeatureNode::Sketch(rect(1, TOP, 20.0, 20.0)), FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New))]);
    let f = face(&d.ok()[0], [1.0, 0.0, 0.0]);
    let frame = inventia_math::PlaneFrame3::from_origin_normal(f.centroid_mm.into(), f.normal.into());
    let mirror_plane = SketchPlaneRef::PlanarFace { source_face_id: f.face_id, frame, pin: Default::default() };
    d.features.push(FeatureNode::Mirror(MirrorData { id: 3, name: "Mirror 1".into(), target_parts: vec![], mirror_plane, merge: true }));
    near(size(&d.ok()[0])[0], 40.0, 1e-6);
    let s = d.sketch(1);
    (s.points[1].x, s.points[2].x) = (35.0, 35.0);
    let p = d.ok();
    assert_eq!(p.len(), 1);
    near(size(&p[0])[0], 70.0, 1e-6);
}

#[test]
fn references_survive_saving_and_loading() {
    let mut d = filleted_plate();
    d.ok();
    let json = serde_json::to_string(&d.features).unwrap();
    let mut again = Doc::new(serde_json::from_str(&json).unwrap());
    // A fresh kernel, and the edge cut in two before the first rebuild.
    again.features.insert(2, FeatureNode::Sketch(lines(3, TOP, &[[25.0, -5.0], [35.0, -5.0], [35.0, 10.0], [25.0, 10.0]], true)));
    again.features.insert(3, FeatureNode::Extrude(extrude(4, 3, 30.0, ExtrudeMode::Remove)));
    near(volume(&again.ok()), 23000.0 - 50.0 * OFF, 1e-6);
}
