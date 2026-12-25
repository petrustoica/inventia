//! Holes, lofts, surfaces, sheet metal and frames, checked against sizes worked out by hand.

mod common;
use common::*;
use std::f64::consts::{FRAC_PI_2, PI};

use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::*;

const TOP: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Top);
const FRONT: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Front);

fn volume(p: &PartBody) -> f64 {
    p.mass_props.volume_mm3
}

fn plate(w: f64, h: f64, t: f64) -> Vec<FeatureNode> {
    vec![FeatureNode::Sketch(rect(1, TOP, w, h)), FeatureNode::Extrude(extrude(2, 1, t, ExtrudeMode::New))]
}

// ---------------------------------------------------------------- holes

fn hole(placement: HolePlacement, diameter_mm: f64) -> HoleData {
    HoleData { id: 20, name: "Hole 1".into(), placement, diameter_mm, depth: HoleDepth::Through, style: HoleStyle::Plain, thread: None, flip: false, target_parts: vec![], merge_all: true }
}

fn at(points: &[[f64; 2]]) -> HolePlacement {
    HolePlacement::Plane { plane: plane_at(10.0), at_mm: points.to_vec() }
}

fn drilled(h: HoleData) -> f64 {
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(FeatureNode::Hole(h));
    let p = ok(f);
    assert_eq!(p.len(), 1);
    24000.0 - volume(&p[0])
}

#[test]
fn holes_take_out_their_exact_volume() {
    let area = |d: f64| PI * d * d / 4.0;
    let two = [[15.0, 20.0], [45.0, 20.0]];
    near(drilled(hole(at(&two), 6.0)), 2.0 * area(6.0) * 10.0, 1e-6);
    let blind = HoleDepth::Blind { depth_mm: 6.0, tip_angle_deg: 118.0 };
    let tip = area(6.0) * (3.0 / 59f64.to_radians().tan()) / 3.0;
    near(drilled(HoleData { depth: blind, ..hole(at(&two[..1]), 6.0) }), area(6.0) * 6.0 + tip, 1e-6);
    let m6 = ScrewSize::find("m6").unwrap();
    let cb = HoleData { style: m6.counterbore(), ..hole(at(&two[..1]), m6.diameter(HoleFit::Normal)) };
    near(drilled(cb), area(11.0) * 6.0 + area(6.6) * 4.0, 1e-6);
    // 90 degrees: as deep as it is wider in radius.
    let cs = HoleData { style: HoleStyle::Countersink { diameter_mm: 12.0, angle_deg: 90.0 }, ..hole(at(&two[..1]), 6.0) };
    let cone = PI * 3.0 / 3.0 * (36.0 + 18.0 + 9.0);
    near(drilled(cs), cone + area(6.0) * 7.0, 1e-6);
    // Overlapping holes are cut one after the other.
    let slot = drilled(hole(at(&[[20.0, 20.0], [23.0, 20.0]]), 6.0));
    assert!(slot > area(6.0) * 10.0 && slot < 2.0 * area(6.0) * 10.0);
}

#[test]
fn holes_sit_on_sketch_points_and_follow_them() {
    let mut s = circle(3, plane_at(10.0), [15.0, 20.0], 1.0);
    s.points.push(DVec2::new(45.0, 20.0));
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(FeatureNode::Sketch(s));
    f.push(FeatureNode::Hole(hole(HolePlacement::Sketch { sketch_id: 3, points: vec![] }, 5.0)));
    let mut d = Doc::new(f);
    let bores = |p: &PartBody| {
        let mut v: Vec<(i64, u32)> = p.mesh.faces.iter().filter_map(|f| if let FaceSurfaceKind::Cylinder { axis_origin, .. } = f.kind { Some((axis_origin.x.round() as i64, f.face_id)) } else { None }).collect();
        v.sort_unstable();
        v
    };
    let a = bores(&d.ok()[0]);
    assert_eq!(a.iter().map(|b| b.0).collect::<Vec<_>>(), [15, 45]);
    d.sketch(3).points[1].x = 5.0;
    let b = bores(&d.ok()[0]);
    assert_eq!(b, [(5, a[1].1), a[0]], "the moved hole keeps its face id");
}

#[test]
fn a_hole_that_misses_says_so() {
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(FeatureNode::Hole(hole(at(&[[200.0, 0.0]]), 6.0)));
    assert!(error(f).contains("do not meet any part"));
}

#[test]
fn a_hole_that_points_away_from_the_part_says_so() {
    let mut d = Doc::new(plate(40.0, 30.0, 10.0));
    let top = face(&d.ok()[0], [0.0, 0.0, 1.0]);
    let plane = SketchPlaneRef::PlanarFace { source_face_id: top.face_id, frame: inventia_math::PlaneFrame3::from_origin_normal(glam::DVec3::new(20.0, 15.0, 10.0), glam::DVec3::Z), pin: Default::default() };
    for (flip, fails) in [(false, false), (true, true)] {
        let mut h = hole(HolePlacement::Plane { plane: plane.clone(), at_mm: vec![[0.0, 0.0]] }, 6.0);
        h.flip = flip;
        d.features.truncate(2);
        d.features.push(FeatureNode::Hole(h));
        assert_eq!(d.build().last_error.is_some_and(|e| e.contains("flip the direction")), fails, "flip {flip}");
    }
}

// ---------------------------------------------------------------- many at once

/// Pins of radius 1, at the given places.
fn pins(id: FeatureId, z: f64, places: &[[f64; 2]]) -> SketchData {
    let mut all = circle(id, plane_at(z), places[0], 1.0);
    for (i, c) in places.iter().enumerate().skip(1) {
        all.points.push(DVec2::from_array(*c));
        all.curves.push(inventia_math::SketchCurve::Circle { id: 100 + i as u32, center_idx: all.points.len() - 1, radius_mm: 1.0 });
    }
    all.recompute_loops();
    all
}

#[test]
fn a_row_of_pins_joins_what_it_touches() {
    // Two plates 5 mm apart in X; the pins stand on them, one stands beside them.
    let mut second = rect(3, TOP, 10.0, 10.0);
    second.points.iter_mut().for_each(|p| p.x += 15.0);
    second.recompute_loops();
    let mut f = plate(10.0, 10.0, 2.0);
    f.extend([FeatureNode::Sketch(second), FeatureNode::Extrude(extrude(4, 3, 2.0, ExtrudeMode::New))]);
    f.push(FeatureNode::Sketch(pins(5, 2.0, &[[3.0, 3.0], [7.0, 7.0], [18.0, 3.0], [40.0, 3.0]])));
    f.push(FeatureNode::Extrude(ExtrudeData { merge_all: true, ..extrude(6, 5, 4.0, ExtrudeMode::Add) }));
    let p = ok(f);
    let pin = PI * 4.0;
    let mut got: Vec<f64> = p.iter().map(volume).collect();
    got.sort_by(f64::total_cmp);
    assert_eq!(got.len(), 3, "the two plates stay apart: {got:?}");
    near(got[0], pin, 1e-6);
    near(got[1], 200.0 + pin, 1e-6);
    near(got[2], 200.0 + 2.0 * pin, 1e-6);
}

#[test]
fn cuts_say_so_when_they_change_nothing() {
    let cut = |z: f64, depth: f64| {
        let mut f = plate(20.0, 20.0, 5.0);
        f.push(FeatureNode::Sketch(circle(3, plane_at(z), [10.0, 10.0], 2.0)));
        f.push(FeatureNode::Extrude(ExtrudeData { merge_all: true, ..extrude(4, 3, depth, ExtrudeMode::Remove) }));
        f
    };
    near(volume(&ok(cut(0.0, 5.0))[0]), 2000.0 - PI * 20.0, 1e-6);
    assert!(error(cut(5.0, 5.0)).contains("does not meet any part"));
    // Splitting in two counts, however little it takes out.
    let mut f = plate(20.0, 20.0, 5.0);
    let mut slit = rect(3, TOP, 0.05, 20.0);
    slit.points.iter_mut().for_each(|p| p.x += 10.0);
    slit.recompute_loops();
    f.extend([FeatureNode::Sketch(slit), FeatureNode::Extrude(ExtrudeData { merge_all: true, ..extrude(4, 3, 5.0, ExtrudeMode::Remove) })]);
    assert_eq!(ok(f).len(), 2);
}

// ---------------------------------------------------------------- lofts

fn loft(sections: Vec<LoftSection>) -> LoftData {
    LoftData { id: 10, name: "Loft 1".into(), sections, ruled: true, surface: false, mode: ExtrudeMode::New, target_parts: vec![], merge_all: true }
}

fn whole(sketch_id: FeatureId) -> LoftSection {
    LoftSection::Sketch { sketch_id, region: None }
}

#[test]
fn lofts_match_the_frustum_formula() {
    let sk = |id, z, r| FeatureNode::Sketch(circle(id, plane_at(z), [0.0, 0.0], r));
    let p = ok(vec![sk(1, 0.0, 10.0), sk(2, 30.0, 5.0), FeatureNode::Loft(loft(vec![whole(1), whole(2)]))]);
    near(volume(&p[0]), PI * 30.0 / 3.0 * (100.0 + 50.0 + 25.0), 1e-3);
    assert!(!p[0].info.surface);
    // To a tip.
    let tip = LoftSection::Point { sketch_id: 2, pt_idx: 0 };
    let p = ok(vec![sk(1, 0.0, 10.0), sk(2, 30.0, 5.0), FeatureNode::Loft(loft(vec![whole(1), tip]))]);
    near(volume(&p[0]), PI * 1000.0, 1e-3);
    // Square to round, as a surface: walls only.
    let square = FeatureNode::Sketch(lines(1, plane_at(0.0), &[[-10.0, -10.0], [10.0, -10.0], [10.0, 10.0], [-10.0, 10.0]], true));
    let p = ok(vec![square, sk(2, 30.0, 5.0), FeatureNode::Loft(LoftData { surface: true, ruled: false, ..loft(vec![whole(1), whole(2)]) })]);
    assert!(p[0].info.surface && volume(&p[0]) == 0.0);
}

#[test]
fn a_loft_from_a_face_follows_the_part_and_keeps_holes() {
    let mut d = Doc::new(plate(40.0, 40.0, 10.0));
    let f = face(&d.ok()[0], [0.0, 0.0, 1.0]);
    let on = SketchPlaneRef::PlanarFace { source_face_id: f.face_id, frame: inventia_math::PlaneFrame3::from_origin_normal(f.centroid_mm.into(), f.normal.into()), pin: Default::default() };
    d.features.push(FeatureNode::Hole(hole(HolePlacement::Plane { plane: on, at_mm: vec![[0.0, 0.0]] }, 10.0)));
    let top = face(&d.ok()[0], [0.0, 0.0, 1.0]);
    let mut upper = lines(5, plane_at(30.0), &[[10.0, 10.0], [30.0, 10.0], [30.0, 30.0], [10.0, 30.0]], true);
    upper.points.push(DVec2::new(20.0, 20.0));
    upper.curves.push(inventia_math::SketchCurve::Circle { id: 9, center_idx: 4, radius_mm: 5.0 });
    upper.recompute_loops();
    let region = upper.regions.iter().find(|r| !r.holes_ccw.is_empty()).unwrap().index;
    d.features.push(FeatureNode::Sketch(upper));
    d.features.push(FeatureNode::Loft(loft(vec![LoftSection::Face(top), LoftSection::Sketch { sketch_id: 5, region: Some(RegionRef::new(5, region)) }])));
    let frustum = |h: f64| h / 3.0 * (1600.0 + 800.0 + 400.0) - PI * 25.0 * h;
    near(volume(&d.ok()[1]), frustum(20.0), 2e-3);
    if let FeatureNode::Extrude(e) = &mut d.features[1] {
        e.depth_mm = 18.0;
    }
    near(volume(&d.ok()[1]), frustum(12.0), 2e-3);
}

#[test]
fn a_smooth_loft_can_cut() {
    let sk = |id, z, r| FeatureNode::Sketch(circle(id, plane_at(z), [30.0, 20.0], r));
    let mut f = plate(60.0, 40.0, 10.0);
    f.extend([sk(5, 0.0, 5.0), sk(6, 5.0, 8.0), sk(7, 10.0, 5.0)]);
    f.push(FeatureNode::Loft(LoftData { ruled: false, mode: ExtrudeMode::Remove, ..loft(vec![whole(5), whole(6), whole(7)]) }));
    let gone = 24000.0 - volume(&ok(f)[0]);
    assert!(gone > PI * 25.0 * 10.0 && gone < PI * 64.0 * 10.0, "{gone}");
}

// ---------------------------------------------------------------- surfaces

#[test]
fn an_open_outline_becomes_a_surface_and_then_a_solid() {
    let open = lines(1, TOP, &[[0.0, 0.0], [30.0, 0.0], [30.0, 20.0]], false);
    let mut f = vec![FeatureNode::Sketch(open), surface(2, SurfaceOp::Extrude { curves: curves(1), depth_mm: 10.0, symmetric: false })];
    let p = ok(f.clone());
    assert_eq!((p.len(), p[0].info.surface, p[0].name.as_str()), (1, true, "Surface 1"));
    near(p[0].mass_props.surface_area_mm2, 500.0, 1e-6);
    f.push(surface(3, SurfaceOp::Thicken { part_id: 1, thickness_mm: 2.0, symmetric: false, mode: ExtrudeMode::New, target_parts: vec![], merge_all: true }));
    let p = ok(f);
    assert_eq!((p.len(), p[0].info.surface), (1, false));
    let v = volume(&p[0]);
    assert!((v - 1000.0).abs() <= 41.0, "two 2 mm walls and their corner: {v}");
}

#[test]
fn thickening_both_ways_is_centred() {
    let f = vec![
        FeatureNode::Sketch(lines(1, TOP, &[[0.0, 0.0], [30.0, 0.0]], false)),
        surface(2, SurfaceOp::Extrude { curves: curves(1), depth_mm: 10.0, symmetric: true }),
        surface(3, SurfaceOp::Thicken { part_id: 1, thickness_mm: 4.0, symmetric: true, mode: ExtrudeMode::New, target_parts: vec![], merge_all: true }),
    ];
    let p = ok(f);
    near(volume(&p[0]), 1200.0, 1e-6);
    let b = p[0].mesh.bounds.unwrap();
    near(f64::from(b.min.y), -2.0, 1e-5);
    near(f64::from(b.min.z), -5.0, 1e-5);
}

/// OpenCASCADE hands back a solid with walls missing for a square-to-round skin: that is an error,
/// and the way the message names works.
#[test]
fn a_square_to_round_duct_is_never_thickened_wrongly() {
    let square = |id, s: f64| FeatureNode::Sketch(lines(id, plane_at(0.0), &[[-s, -s], [s, -s], [s, s], [-s, s]], true));
    let round = |id, r| FeatureNode::Sketch(circle(id, plane_at(80.0), [0.0, 0.0], r));
    let mut d = Doc::new(vec![square(1, 30.0), round(2, 20.0), FeatureNode::Loft(LoftData { surface: true, ..loft(vec![whole(1), whole(2)]) })]);
    d.features.push(surface(3, SurfaceOp::Thicken { part_id: 1, thickness_mm: 2.0, symmetric: false, mode: ExtrudeMode::New, target_parts: vec![], merge_all: true }));
    let s = d.build();
    assert!(s.last_error.unwrap().contains("make the outside as a solid and cut the inside out"));
    assert!(s.parts[0].info.surface, "the skin is still there");

    let inside = LoftData { id: 11, mode: ExtrudeMode::Remove, ..loft(vec![whole(4), whole(5)]) };
    let p = ok(vec![square(1, 30.0), round(2, 20.0), FeatureNode::Loft(loft(vec![whole(1), whole(2)])), square(4, 28.0), round(5, 18.0), FeatureNode::Loft(inside)]);
    near(volume(&p[0]), s.parts[0].mass_props.surface_area_mm2 * 2.0, 0.06);
}

#[test]
fn six_sides_sewn_together_are_a_solid() {
    // Walls by surface extrude, floor and lid by fill.
    let f = vec![
        FeatureNode::Sketch(rect(1, TOP, 30.0, 20.0)),
        FeatureNode::Sketch(rect(2, plane_at(10.0), 30.0, 20.0)),
        surface(3, SurfaceOp::Extrude { curves: curves(1), depth_mm: 10.0, symmetric: false }),
        surface(4, SurfaceOp::Fill { curves: curves(1) }),
        surface(5, SurfaceOp::Fill { curves: curves(2) }),
        surface(6, SurfaceOp::Sew { parts: vec![1, 2, 3], tolerance_mm: 0.01 }),
    ];
    let p = ok(f.clone());
    assert_eq!((p.len(), p[0].part_id, p[0].info.surface), (1, 1, false));
    near(volume(&p[0]), 6000.0, 1e-6);
    // Without the lid it stays a surface.
    let mut open = f;
    open.remove(4);
    open[4] = surface(6, SurfaceOp::Sew { parts: vec![1, 2], tolerance_mm: 0.01 });
    let p = ok(open);
    assert_eq!((p.len(), p[0].info.surface), (1, true));
}

#[test]
fn surfaces_revolve_sweep_and_patch() {
    let line = lines(1, FRONT, &[[10.0, 0.0], [10.0, 20.0]], false);
    let p = ok(vec![FeatureNode::Sketch(line.clone()), surface(2, SurfaceOp::Revolve { curves: curves(1), axis: RevolveAxis::WorldZ, angle_deg: 180.0, symmetric: false })]);
    near(p[0].mass_props.surface_area_mm2, PI * 10.0 * 20.0, 1e-6);
    let path = lines(3, TOP, &[[10.0, 0.0], [10.0, 50.0]], false);
    let p = ok(vec![FeatureNode::Sketch(line), FeatureNode::Sketch(path), surface(4, SurfaceOp::Sweep { curves: curves(1), path: curves(3) })]);
    near(p[0].mass_props.surface_area_mm2, 1000.0, 1e-6);
    // A patch over edges that do not lie in one plane.
    let mut d = Doc::new(plate(30.0, 30.0, 10.0));
    let p = d.ok();
    let z = |p: [f32; 3], z: f32| (p[2] - z).abs() < 1e-3;
    let near0 = |v: f32, w: f32| (v - w).abs() < 1e-3;
    let edges = vec![
        edge(&p[0], |q| z(q, 10.0) && near0(q[1], 0.0)),
        edge(&p[0], |q| near0(q[0], 30.0) && near0(q[1], 0.0)),
        edge(&p[0], |q| z(q, 0.0) && near0(q[0], 30.0)),
        edge(&p[0], |q| near0(q[0], 30.0) && near0(q[1], 30.0)),
        edge(&p[0], |q| z(q, 10.0) && near0(q[1], 30.0)),
        edge(&p[0], |q| z(q, 10.0) && near0(q[0], 0.0)),
    ];
    d.features.push(surface(5, SurfaceOp::Fill { curves: CurveSet { edges, ..Default::default() } }));
    let p = d.ok();
    assert!(p[1].info.surface && p[1].mass_props.surface_area_mm2 > 900.0);
}

#[test]
fn offsets_copy_faces() {
    let mut d = Doc::new(plate(30.0, 20.0, 10.0));
    let p = d.ok();
    let faces = vec![face(&p[0], [0.0, 0.0, 1.0]), face(&p[0], [1.0, 0.0, 0.0])];
    for (distance_mm, area) in [(0.0, 800.0), (5.0, 35.0 * 20.0 + 15.0 * 20.0)] {
        d.features.truncate(2);
        d.features.push(surface(5, SurfaceOp::Offset { faces: faces.clone(), distance_mm }));
        let p = d.ok();
        assert_eq!(p.len(), 2);
        near(p[1].mass_props.surface_area_mm2, area, 1e-6);
    }
}

#[test]
fn a_plane_or_a_surface_cuts_a_solid() {
    let cut = |tool, keep, keep_tool| surface(9, SurfaceOp::Cut { targets: vec![1], tool, keep, keep_tool });
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(cut(CutTool::Plane(plane_at(4.0)), CutKeep::Both, false));
    let p = ok(f);
    assert_eq!((p.len(), p[0].part_id), (2, 1));
    let mut v = [volume(&p[0]), volume(&p[1])];
    v.sort_by(f64::total_cmp);
    near(v[0], 9600.0, 1e-6);
    near(v[1], 14400.0, 1e-6);
    for (keep, z) in [(CutKeep::Front, 6.0), (CutKeep::Back, 4.0)] {
        let mut f = plate(60.0, 40.0, 10.0);
        f.push(cut(CutTool::Plane(plane_at(4.0)), keep, false));
        let p = ok(f);
        assert_eq!(p.len(), 1);
        near(volume(&p[0]), 2400.0 * z, 1e-6);
    }
    // A bent surface as the knife; it is used up.
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(FeatureNode::Sketch(lines(5, TOP, &[[-5.0, 10.0], [30.0, 10.0], [30.0, 50.0]], false)));
    f.push(surface(6, SurfaceOp::Extrude { curves: curves(5), depth_mm: 40.0, symmetric: true }));
    f.push(cut(CutTool::Part(2), CutKeep::Both, false));
    let p = ok(f);
    assert_eq!(p.len(), 2);
    let small = volume(&p[0]).min(volume(&p[1]));
    near(small, 30.0 * 30.0 * 10.0, 1e-6);
    let mut f = plate(60.0, 40.0, 10.0);
    f.push(cut(CutTool::Plane(plane_at(50.0)), CutKeep::Both, false));
    assert!(error(f).contains("does not cut all the way"));
}

#[test]
fn a_surface_is_trimmed_and_never_merged_into_solids() {
    let f = vec![
        FeatureNode::Sketch(lines(1, TOP, &[[0.0, 0.0], [30.0, 0.0]], false)),
        surface(2, SurfaceOp::Extrude { curves: curves(1), depth_mm: 10.0, symmetric: false }),
        surface(3, SurfaceOp::Cut { targets: vec![1], tool: CutTool::Plane(plane_at(4.0)), keep: CutKeep::Front, keep_tool: false }),
        FeatureNode::Sketch(rect(4, TOP, 30.0, 20.0)),
        FeatureNode::Extrude(extrude(5, 4, 10.0, ExtrudeMode::Add)),
    ];
    let p = ok(f);
    assert_eq!(p.len(), 2, "the box next to the surface is a part of its own");
    near(p[0].mass_props.surface_area_mm2, 180.0, 1e-6);
    near(volume(&p[1]), 6000.0, 1e-6);
}

// ---------------------------------------------------------------- sheet metal

const SHEET: SheetParams = SheetParams { thickness_mm: 2.0, radius_mm: 3.0, k_factor: 0.4 };

fn sheet(id: FeatureId, op: SheetMetalOp) -> FeatureNode {
    FeatureNode::SheetMetal(SheetMetalData { id, name: format!("Sheet {id}"), op })
}

fn base(w: f64, h: f64) -> Vec<FeatureNode> {
    vec![FeatureNode::Sketch(rect(1, TOP, w, h)), sheet(2, SheetMetalOp::Base { sketch_id: 1, selected_regions: vec![], flip: false, params: SHEET })]
}

fn flange(edges: Vec<EdgeRef>, length_mm: f64, inside: bool) -> SheetMetalOp {
    SheetMetalOp::Flange { edges, length_mm, angle_deg: 90.0, radius_mm: None, gap_start_mm: 0.0, gap_end_mm: 0.0, inside, flip: false }
}

fn flat(face: Option<FaceRef>) -> FeatureNode {
    sheet(30, SheetMetalOp::FlatPattern { part_id: 1, face, k_factor: None })
}

/// Length of the neutral line in a 90 degree bend of [`SHEET`].
const BEND: f64 = FRAC_PI_2 * (3.0 + 0.4 * 2.0);

fn top_edge_x(p: &PartBody, x: f32) -> EdgeRef {
    edge(p, |q| (q[0] - x).abs() < 1e-3 && (q[2] - 2.0).abs() < 1e-3)
}

#[test]
fn a_flange_folds_up_and_unfolds_to_the_right_length() {
    let mut d = Doc::new(base(60.0, 40.0));
    let p = d.ok();
    assert_eq!(p[0].info.sheet, Some(SHEET));
    d.features.push(sheet(3, flange(vec![top_edge_x(&p[0], 60.0)], 25.0, false)));
    d.features.push(flat(None));
    let p = d.ok();
    assert_eq!(p.len(), 2);
    // Outside height 25 from the underside; the bend adds radius + thickness to the length.
    let s = size(&p[0]);
    for (a, b) in s.into_iter().zip([65.0, 40.0, 25.0]) {
        near(a, b, 1e-5);
    }
    let bend_area = PI / 4.0 * (25.0 - 9.0);
    near(volume(&p[0]), 40.0 * (60.0 * 2.0 + bend_area + 20.0 * 2.0), 1e-6);
    let s = size(&p[1]);
    near(s[0].max(s[1]), 60.0 + BEND + 20.0, 1e-5);
    near(s[0].min(s[1]), 40.0, 1e-5);
    near(s[2], 2.0, 1e-5);
    near(volume(&p[1]), 40.0 * 2.0 * (80.0 + BEND), 1e-6);
    let bends = &p[1].info.bends;
    assert_eq!(bends.len(), 1);
    near(bends[0].angle_deg.abs(), 90.0, 1e-9);
    near(bends[0].radius_mm, 3.0, 1e-9);
    near((glam::DVec3::from_array(bends[0].start_mm) - glam::DVec3::from_array(bends[0].end_mm)).length(), 40.0, 1e-9);
}

#[test]
fn a_box_with_inside_flanges_keeps_its_outside_size_and_unfolds_with_its_holes() {
    let mut d = Doc::new(base(60.0, 40.0));
    let p = d.ok();
    let y = |v: f32| edge(&p[0], move |q| (q[1] - v).abs() < 1e-3 && (q[2] - 2.0).abs() < 1e-3);
    let edges = vec![top_edge_x(&p[0], 0.0), top_edge_x(&p[0], 60.0), y(0.0), y(40.0)];
    d.features.push(sheet(3, flange(edges, 20.0, true)));
    let side = SketchPlaneRef::Datum(DatumPlane::Right);
    d.features.push(FeatureNode::Hole(HoleData { depth: HoleDepth::Through, ..hole(HolePlacement::Plane { plane: side, at_mm: vec![[20.0, 14.0]] }, 6.0) }));
    if let FeatureNode::Hole(h) = d.features.last_mut().unwrap() {
        h.flip = true;
    }
    d.features.push(flat(None));
    let p = d.ok();
    assert_eq!(p.len(), 2);
    for (a, b) in size(&p[0]).into_iter().zip([60.0, 40.0, 20.0]) {
        near(a, b, 1e-5);
    }
    assert_eq!(p[1].info.bends.len(), 4);
    let mut s = size(&p[1]);
    s.sort_by(f64::total_cmp);
    // Each side: 5 mm setback off the plate, then the bend and 15 mm of wall.
    near(s[1], 30.0 + 2.0 * (BEND + 15.0), 1e-5);
    near(s[2], 50.0 + 2.0 * (BEND + 15.0), 1e-5);
    let round = p[1].mesh.faces.iter().filter(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { radius_mm, .. } if (radius_mm - 3.0).abs() < 1e-6)).count();
    assert_eq!(round, 2, "both walls keep their hole");
}

#[test]
fn walls_can_be_narrower_or_fold_the_other_way() {
    let mut d = Doc::new(base(60.0, 40.0));
    let e = top_edge_x(&d.ok()[0], 60.0);
    let op = SheetMetalOp::Flange { edges: vec![e], length_mm: 25.0, angle_deg: 45.0, radius_mm: Some(1.0), gap_start_mm: 5.0, gap_end_mm: 10.0, inside: false, flip: true };
    d.features.push(sheet(3, op));
    d.features.push(flat(None));
    let p = d.ok();
    assert!(p[0].mesh.bounds.unwrap().min.z < -10.0, "folded down");
    near(p[1].info.bends[0].angle_deg.abs(), 45.0, 1e-6);
    near((glam::DVec3::from_array(p[1].info.bends[0].start_mm) - glam::DVec3::from_array(p[1].info.bends[0].end_mm)).length(), 25.0, 1e-6);
}

#[test]
fn a_contour_rounds_its_corners_and_unfolds() {
    // U channel: 30 up, 50 across, 30 down, drawn on its outside.
    let u = lines(1, FRONT, &[[0.0, 30.0], [0.0, 0.0], [50.0, 0.0], [50.0, 30.0]], false);
    let op = SheetMetalOp::Contour { sketch_id: 1, curve_ids: vec![], width_mm: 100.0, symmetric: false, flip: false, params: SHEET };
    let p = ok(vec![FeatureNode::Sketch(u.clone()), sheet(2, op), flat(None)]);
    let s = size(&p[0]);
    near(s[0], 50.0, 1e-5);
    near(s[1], 100.0, 1e-5);
    near(s[2], 30.0, 1e-5);
    let mut s = size(&p[1]);
    s.sort_by(f64::total_cmp);
    near(s[1], 100.0, 1e-5);
    near(s[2], 25.0 + BEND + 40.0 + BEND + 25.0, 1e-5);
    // The other side of the lines: they are the inside then.
    let op = SheetMetalOp::Contour { sketch_id: 1, curve_ids: vec![], width_mm: 100.0, symmetric: false, flip: true, params: SHEET };
    near(size(&ok(vec![FeatureNode::Sketch(u), sheet(2, op)])[0])[0], 54.0, 1e-5);
}

#[test]
fn a_block_is_not_a_sheet() {
    let mut d = Doc::new(plate(60.0, 40.0, 10.0));
    let e = edge(&d.ok()[0], |q| (q[0] - 60.0).abs() < 1e-3 && (q[2] - 10.0).abs() < 1e-3);
    d.features.push(sheet(3, flange(vec![e], 5.0, false)));
    assert!(d.build().last_error.unwrap().contains("longer than its bend"));
}

#[test]
fn a_flat_pattern_exports_its_bend_lines() {
    let mut d = Doc::new(base(60.0, 40.0));
    let e = top_edge_x(&d.ok()[0], 60.0);
    d.features.push(sheet(3, flange(vec![e], 25.0, false)));
    d.features.push(flat(None));
    let p = d.ok();
    let top = face(&p[1], [0.0, 0.0, 1.0]);
    let path = std::env::temp_dir().join(format!("inventia_flat_{}.dxf", std::process::id()));
    d.kernel.export_faces_dxf_file(path.to_str().unwrap(), &[top.face_id]).unwrap();
    let dxf = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(dxf.matches("\nBEND_").count(), 1);
}

// ---------------------------------------------------------------- frames

const TUBE: FrameProfile = FrameProfile::RectTube { w_mm: 40.0, h_mm: 40.0, wall_mm: 3.0, radius_mm: 0.0 };
const TUBE_AREA: f64 = 1600.0 - 34.0 * 34.0;

fn frame(corner: FrameCorner, profile: FrameProfile, lines_mm: Vec<[[f64; 3]; 2]>) -> FrameData {
    FrameData { id: 10, name: "Frame 1".into(), paths: if lines_mm.is_empty() { vec![curves(1)] } else { vec![] }, lines_mm, profile, rotation_deg: 0.0, corner }
}

fn beams(p: &[PartBody]) -> Vec<(f64, [f64; 2])> {
    p.iter().map(|p| p.info.beam.as_ref().map(|b| (b.length_mm, b.end_angles_deg)).unwrap()).collect()
}

#[test]
fn a_mitred_rectangle_closes_and_lists_its_pieces() {
    let mut d = Doc::new(vec![FeatureNode::Sketch(rect(1, TOP, 500.0, 300.0)), FeatureNode::Frame(frame(FrameCorner::Miter, TUBE, vec![]))]);
    let p = d.ok();
    assert_eq!(beams(&p), [(540.0, [45.0; 2]), (340.0, [45.0; 2]), (540.0, [45.0; 2]), (340.0, [45.0; 2])]);
    // Mitres leave the length along the centre line.
    near(p.iter().map(volume).sum::<f64>(), TUBE_AREA * 1600.0, 1e-6);
    let list = cut_list(&p);
    assert_eq!(list.iter().map(|r| (r.count, r.beam.length_mm)).collect::<Vec<_>>(), [(2, 540.0), (2, 340.0)]);
    // A member keeps its part when another line goes.
    let third = p[2].part_id;
    d.sketch(1).curves.remove(0);
    d.sketch(1).recompute_loops();
    let p = d.ok();
    assert!(p.len() == 3 && p.iter().any(|q| q.part_id == third && q.info.beam.as_ref().unwrap().length_mm > 500.0));
}

#[test]
fn butt_corners_run_one_member_through() {
    let l = vec![[[0.0; 3], [500.0, 0.0, 0.0]], [[0.0; 3], [0.0, 300.0, 0.0]]];
    let p = ok(vec![FeatureNode::Frame(frame(FrameCorner::Butt, TUBE, l))]);
    assert_eq!(beams(&p), [(520.0, [0.0; 2]), (280.0, [0.0; 2])]);
}

#[test]
fn posts_and_rails_stop_against_what_they_meet() {
    // Mitred corner with a post on it, and a rail that ends in the middle of a member.
    let l = vec![
        [[0.0; 3], [500.0, 0.0, 0.0]],
        [[0.0; 3], [0.0, 300.0, 0.0]],
        [[0.0; 3], [0.0, 0.0, 400.0]],
        [[250.0, 0.0, 0.0], [250.0, 300.0, 0.0]],
    ];
    let p = ok(vec![FeatureNode::Frame(frame(FrameCorner::Miter, TUBE, l))]);
    let b = beams(&p);
    assert_eq!((b[0].0, b[1].0, b[2].0, b[3].0), (520.0, 320.0, 380.0, 280.0));
}

#[test]
fn members_stop_at_those_of_an_earlier_frame() {
    // Two posts, then thinner rails between their middles: one square, one leaning, one corner on a post.
    let posts = frame(FrameCorner::Miter, TUBE, vec![[[0.0; 3], [0.0, 0.0, 600.0]], [[500.0, 0.0, 0.0], [500.0, 0.0, 600.0]]]);
    let thin = FrameProfile::RectTube { w_mm: 30.0, h_mm: 30.0, wall_mm: 2.0, radius_mm: 0.0 };
    let l = vec![[[0.0, 0.0, 100.0], [500.0, 0.0, 100.0]], [[0.0, 0.0, 200.0], [500.0, 0.0, 500.0]], [[0.0, 0.0, 100.0], [0.0, 300.0, 100.0]]];
    let rails = FrameData { id: 11, ..frame(FrameCorner::Miter, thin, l) };
    let p = ok(vec![FeatureNode::Frame(posts), FeatureNode::Frame(rails)]);
    let b = beams(&p);
    assert_eq!((b[0].0, b[2], b[4]), (600.0, (460.0, [0.0; 2]), (280.0, [0.0; 2])));
    // Leaning: 460 mm apart along X, and as wide again as the slanted ends reach.
    let lean = (3.0f64 / 5.0).atan();
    near(b[3].0, 460.0 / lean.cos() + 30.0 * lean.tan(), 1e-4);
    near(b[3].1[0], lean.to_degrees(), 1e-3);
    near(volume(&p[3]), (900.0 - 676.0) * 460.0 / lean.cos(), 1e-6);
}

#[test]
fn every_standard_profile_builds() {
    let area = |p: &FrameProfile| volume(&ok(vec![FeatureNode::Frame(frame(FrameCorner::None, *p, vec![[[0.0; 3], [100.0, 0.0, 0.0]]]))])[0]) / 100.0;
    for p in &FRAME_PROFILES {
        assert!(p.problem().is_none(), "{}", p.label());
        let (w, h) = p.size();
        assert!(area(p) > 0.0 && area(p) < w * h, "{}", p.label());
    }
    near(area(&FrameProfile::RoundTube { d_mm: 20.0, wall_mm: 2.0 }), PI * (100.0 - 64.0), 1e-6);
    near(area(&FrameProfile::RectTube { w_mm: 40.0, h_mm: 20.0, wall_mm: 2.0, radius_mm: 4.0 }), 800.0 - (4.0 - PI) * 16.0 - (36.0 * 16.0 - (4.0 - PI) * 4.0), 1e-6);
    near(area(&FrameProfile::IBeam { w_mm: 46.0, h_mm: 80.0, web_mm: 3.8, flange_mm: 5.2 }), 2.0 * 46.0 * 5.2 + 69.6 * 3.8, 1e-6);
    near(area(&FrameProfile::Channel { w_mm: 45.0, h_mm: 80.0, web_mm: 6.0, flange_mm: 8.0 }), 2.0 * 45.0 * 8.0 + 64.0 * 6.0, 1e-6);
}

#[test]
fn previews_show_what_a_feature_adds() {
    let mut d = Doc::new(plate(60.0, 40.0, 10.0));
    d.ok();
    let (m, cut) = d.kernel.eval_preview(Some(&FeatureNode::Hole(hole(at(&[[20.0, 20.0]]), 6.0))));
    assert!(cut && m.unwrap().bounds.unwrap().max.x < 24.0);
    let (m, cut) = d.kernel.eval_preview(Some(&FeatureNode::Frame(frame(FrameCorner::Miter, TUBE, vec![[[0.0; 3], [100.0, 0.0, 0.0]]]))));
    assert!(!cut && m.is_some());
}
