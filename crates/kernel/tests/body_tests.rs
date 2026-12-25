//! Shells, moved, copied and deleted parts, and patterns, checked against sizes worked out by hand.

mod common;
use common::*;
use std::collections::HashMap;
use std::f64::consts::PI;

use inventia_kernel::{CadKernel, OcctKernel, PartOverrides};
use inventia_math::{DVec3, DatumPlane};
use inventia_protocol::*;

const TOP: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Top);
const X: RevolveAxis = RevolveAxis::WorldX;
const Y: RevolveAxis = RevolveAxis::WorldY;
const Z: RevolveAxis = RevolveAxis::WorldZ;

fn volume(p: &PartBody) -> f64 {
    p.mass_props.volume_mm3
}

fn body(id: FeatureId, op: BodyOp) -> FeatureNode {
    FeatureNode::Body(BodyData { id, name: op.label().into(), op })
}

/// 60 x 40 x 10 with a corner at the origin.
fn plate() -> Vec<FeatureNode> {
    vec![FeatureNode::Sketch(rect(1, TOP, 60.0, 40.0)), FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New))]
}

fn with(mut f: Vec<FeatureNode>, more: impl IntoIterator<Item = FeatureNode>) -> Vec<FeatureNode> {
    f.extend(more);
    f
}

const UP: [f64; 3] = [0.0, 0.0, 1.0];

fn bounds(p: &PartBody) -> ([f32; 3], [f32; 3]) {
    let b = p.mesh.bounds.unwrap();
    (b.min.to_array(), b.max.to_array())
}

fn close(a: [f32; 3], b: [f32; 3]) {
    assert!(a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-3), "{a:?} is not {b:?}");
}

#[test]
fn a_shell_leaves_walls_of_the_given_thickness() {
    let shell = |open: bool, outside: bool| {
        let part = &ok(plate())[0];
        let faces = if open { vec![face(part, UP)] } else { vec![] };
        let p = ok(with(plate(), [body(3, BodyOp::Shell { part_id: 1, faces, thickness_mm: 2.0, outside })]));
        assert_eq!(p.len(), 1);
        volume(&p[0])
    };
    near(shell(true, false), 24000.0 - 56.0 * 36.0 * 8.0, 1e-6);
    near(shell(false, false), 24000.0 - 56.0 * 36.0 * 6.0, 1e-6);
    near(shell(true, true), 64.0 * 44.0 * 12.0 - 24000.0, 1e-6);
    near(shell(false, true), 64.0 * 44.0 * 14.0 - 24000.0, 1e-6);
}

/// A wall that does not fit is refused, and the part stays as it was.
#[test]
fn a_shell_that_does_not_fit_says_so() {
    let mut d = Doc::new(with(plate(), [body(3, BodyOp::Shell { part_id: 1, faces: vec![], thickness_mm: 6.0, outside: false })]));
    let out = d.build();
    assert!(out.last_error.as_ref().is_some_and(|e| e.contains("thinner")), "{:?}", out.last_error);
    near(volume(&out.parts[0]), 24000.0, 1e-6);
}

/// The open face is found again after the part changed, and the hollow follows.
#[test]
fn a_shell_follows_its_part() {
    let part = ok(plate()).remove(0);
    let mut d = Doc::new(with(plate(), [body(3, BodyOp::Shell { part_id: 1, faces: vec![face(&part, UP)], thickness_mm: 1.0, outside: false })]));
    d.ok();
    let FeatureNode::Extrude(e) = &mut d.features[1] else { unreachable!() };
    e.depth_mm = 20.0;
    near(volume(&d.ok()[0]), 48000.0 - 58.0 * 38.0 * 19.0, 1e-6);
}

#[test]
fn parts_are_moved_copied_and_deleted() {
    let turn = |copy| body(3, BodyOp::Move { parts: vec![1], by_mm: [100.0, 0.0, 5.0], axis: Z, angle_deg: 90.0, copy });
    let moved = ok(with(plate(), [turn(false)]));
    assert_eq!(moved.len(), 1);
    // 60 along x becomes 60 along y, 40 along y becomes -40 along x.
    close(bounds(&moved[0]).0, [60.0, 0.0, 5.0]);
    close(bounds(&moved[0]).1, [100.0, 60.0, 15.0]);
    let copied = ok(with(plate(), [turn(true)]));
    assert_eq!(copied.len(), 2);
    close(bounds(&copied[0]).0, [0.0; 3]);
    close(bounds(&copied[1]).0, [60.0, 0.0, 5.0]);
    assert_eq!(copied[1].name, format!("{} (2)", copied[0].name));
    let left = ok(with(plate(), [turn(true), body(4, BodyOp::Delete { parts: vec![1] })]));
    assert_eq!(left.iter().map(|p| p.part_id).collect::<Vec<_>>(), [copied[1].part_id]);
}

/// Turning about an axis that is not at the origin leaves points on it in place.
#[test]
fn a_part_turns_about_the_axis_it_is_given() {
    let axis = RevolveAxis::Custom { origin_mm: [60.0, 40.0, 0.0], dir: [0.0, 0.0, 1.0] };
    let p = ok(with(plate(), [body(3, BodyOp::Move { parts: vec![1], by_mm: [0.0; 3], axis, angle_deg: 180.0, copy: false })]));
    close(bounds(&p[0]).0, [60.0, 40.0, 0.0]);
    close(bounds(&p[0]).1, [120.0, 80.0, 10.0]);
}

fn linear(parts: Vec<PartId>, features: Vec<FeatureId>, join: bool, spacing_mm: f64, count: u32, second: Option<(RevolveAxis, f64, u32)>) -> BodyOp {
    let (axis2, spacing2_mm, count2) = second.map_or((None, 0.0, 0), |(a, s, n)| (Some(a), s, n));
    BodyOp::Linear { parts, features, join, axis: X, spacing_mm, count, axis2, spacing2_mm, count2 }
}

#[test]
fn a_pattern_of_parts_makes_copies_or_one_part() {
    let p = ok(with(plate(), [body(3, linear(vec![1], vec![], false, 100.0, 3, Some((Y, -50.0, 2))))]));
    assert_eq!(p.len(), 6);
    p.iter().for_each(|p| near(volume(p), 24000.0, 1e-6));
    close(bounds(&p[5]).0, [200.0, -50.0, 0.0]);
    let names: std::collections::HashSet<&str> = p.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names.len(), 6, "{names:?}");
    // Overlapping by 10: one part.
    let one = ok(with(plate(), [body(3, linear(vec![1], vec![], true, 50.0, 3, None))]));
    assert_eq!(one.len(), 1);
    near(volume(&one[0]), 160.0 * 400.0, 1e-6);
    // Too far apart to be one: nothing is lost.
    let apart = ok(with(plate(), [body(3, linear(vec![1], vec![], true, 100.0, 3, None))]));
    assert_eq!(apart.len(), 3);
}

fn hole(id: FeatureId, at_mm: [f64; 2]) -> FeatureNode {
    FeatureNode::Hole(HoleData {
        id,
        name: "Hole 1".into(),
        placement: HolePlacement::Plane { plane: plane_at(10.0), at_mm: vec![at_mm] },
        diameter_mm: 4.0,
        depth: HoleDepth::Through,
        style: HoleStyle::Plain,
        thread: None,
        flip: false,
        target_parts: vec![],
        merge_all: true,
    })
}

fn bores(p: &PartBody) -> Vec<u32> {
    let mut v: Vec<u32> = p.mesh.faces.iter().filter(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { .. })).map(|f| f.face_id).collect();
    v.sort_unstable();
    v.dedup();
    v
}

#[test]
fn a_pattern_repeats_a_hole_and_follows_it() {
    let one = PI * 4.0 * 10.0;
    let grid = body(4, linear(vec![], vec![3], false, 10.0, 4, Some((Y, 10.0, 3))));
    let mut d = Doc::new(with(plate(), [hole(3, [10.0, 10.0]), grid]));
    let p = d.ok();
    assert_eq!(p.len(), 1);
    near(volume(&p[0]), 24000.0 - 12.0 * one, 1e-6);
    assert_eq!(bores(&p[0]).len(), 12, "every hole has a number of its own");
    let FeatureNode::Hole(h) = &mut d.features[2] else { unreachable!() };
    h.diameter_mm = 6.0;
    let after = d.ok();
    near(volume(&after[0]), 24000.0 - 12.0 * PI * 9.0 * 10.0, 1e-6);
    assert_eq!(bores(&p[0]), bores(&after[0]), "and keeps it");
}

#[test]
fn a_circular_pattern_goes_round_its_axis() {
    let axis = RevolveAxis::Custom { origin_mm: [30.0, 20.0, 0.0], dir: [0.0, 0.0, 1.0] };
    let round = |angle_deg, count| body(4, BodyOp::Circular { parts: vec![], features: vec![3], join: false, axis, angle_deg, count });
    let p = ok(with(plate(), [hole(3, [40.0, 20.0]), round(360.0, 6)]));
    near(volume(&p[0]), 24000.0 - 6.0 * PI * 4.0 * 10.0, 1e-6);
    // 90 degrees: the last of the three is a quarter turn away, above the axis.
    let p = ok(with(plate(), [hole(3, [40.0, 20.0]), round(90.0, 3)]));
    let at = |x: f64, y: f64| {
        p[0].mesh.faces.iter().any(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { axis_origin, .. } if (DVec3::new(axis_origin.x, axis_origin.y, 0.0) - DVec3::new(x, y, 0.0)).length() < 1e-6))
    };
    assert!(at(40.0, 20.0) && at(30.0, 30.0) && bores(&p[0]).len() == 3);
}

/// An added rib is repeated too, a fillet cannot be, and a pattern of one makes no sense.
#[test]
fn a_pattern_says_what_it_cannot_do() {
    let rib = || [FeatureNode::Sketch(rect(3, plane_at(10.0), 5.0, 40.0)), FeatureNode::Extrude(extrude(4, 3, 8.0, ExtrudeMode::Add))];
    let p = ok(with(with(plate(), rib()), [body(5, linear(vec![], vec![4], false, 10.0, 5, None))]));
    assert_eq!(p.len(), 1);
    near(volume(&p[0]), 24000.0 + 5.0 * 1600.0, 1e-6);
    let why = |op: BodyOp| error(with(plate(), [body(5, op)]));
    assert!(why(linear(vec![], vec![1], false, 10.0, 5, None)).contains("add or cut"));
    assert!(why(linear(vec![1], vec![], false, 10.0, 1, None)).contains("2 or more"));
    assert!(why(linear(vec![1], vec![], false, 0.0, 3, None)).contains("spacing"));
    assert!(why(linear(vec![1], vec![], false, 10.0, 5000, None)).contains("at most"));
    assert!(why(linear(vec![], vec![], false, 10.0, 3, None)).contains("pick"));
}

/// A copy is made of what its original is made of, until it gets a material of its own.
#[test]
fn copies_take_material_and_colour_along() {
    let mut f = with(plate(), [body(3, linear(vec![1], vec![], false, 100.0, 3, None))]);
    let materials = HashMap::from([(1, PartMaterial::steel()), (3, PartMaterial::abs())]);
    let colors = HashMap::from([(1, [1.0, 0.0, 0.0, 1.0])]);
    let out = OcctKernel::default().rebuild(&mut f, None, None, &PartOverrides::new(&HashMap::new(), &colors, &materials)).unwrap();
    let got: Vec<_> = out.parts.iter().map(|p| (p.part_id, p.material.as_ref().map(|m| m.name.as_str()), p.color_rgba[0])).collect();
    assert_eq!(got, [(1, Some("Steel S235"), 1.0), (2, Some("Steel S235"), 1.0), (3, Some("ABS"), 1.0)]);
}

/// So are a mirrored part and the pieces of a split one.
#[test]
fn mirrored_and_split_parts_keep_the_material() {
    let mirror = FeatureNode::Mirror(MirrorData { id: 3, name: "Mirror 1".into(), target_parts: vec![1], mirror_plane: SketchPlaneRef::Datum(DatumPlane::Right), merge: false });
    let split = surface(4, SurfaceOp::Cut { targets: vec![1], tool: CutTool::Plane(plane_at(5.0)), keep: CutKeep::Both, keep_tool: false });
    let mut f = with(plate(), [mirror, split]);
    let materials = HashMap::from([(1, PartMaterial::steel())]);
    let out = OcctKernel::default().rebuild(&mut f, None, None, &PartOverrides::new(&HashMap::new(), &HashMap::new(), &materials)).unwrap();
    assert_eq!(out.parts.len(), 3);
    assert!(out.parts.iter().all(|p| p.material == Some(PartMaterial::steel())));
}
