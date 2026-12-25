//! Splines in sketches become exact curves of the solid.

mod common;
use common::*;

use inventia_math::{DVec2, DatumPlane, SketchCurve, bezier_at, spline_through};
use inventia_protocol::*;

const TOP: SketchPlaneRef = SketchPlaneRef::Datum(DatumPlane::Top);

fn sketch(id: FeatureId, points: Vec<DVec2>, curves: Vec<SketchCurve>) -> SketchData {
    let mut s = SketchData::new(id, "Spline".into(), TOP);
    (s.points, s.curves) = (points, curves);
    s.recompute_loops();
    s
}

/// Area inside the curves of a closed sketch, from many points on them.
fn area(s: &SketchData) -> f64 {
    let mut twice = 0.0;
    for c in &s.curves {
        let at = |i: usize| match c.bezier(&s.points) {
            Some(b) => bezier_at(&b, i as f64 / 4000.0),
            None => { let p = c.sample_polyline(&s.points, 16); p[0].lerp(p[1], i as f64 / 4000.0) }
        };
        twice += (0..4000).map(|i| at(i).perp_dot(at(i + 1))).sum::<f64>();
    }
    (twice / 2.0).abs()
}

fn extruded(s: SketchData) -> PartBody {
    let id = s.id;
    let mut p = ok(vec![FeatureNode::Sketch(s), FeatureNode::Extrude(extrude(9, id, 10.0, ExtrudeMode::New))]);
    assert_eq!(p.len(), 1);
    p.remove(0)
}

fn ring(n: usize) -> Vec<DVec2> {
    (0..n).map(|i| DVec2::from_angle(std::f64::consts::TAU * i as f64 / n as f64) * if i % 2 == 0 { 30.0 } else { 24.0 }).collect()
}

#[test]
fn a_closed_spline_is_exact() {
    let s = sketch(1, ring(8), spline_through(&(0..8).collect::<Vec<_>>(), true, 1));
    let want = area(&s) * 10.0;
    let p = extruded(s);
    near(p.mass_props.volume_mm3, want, 1e-4);
    assert_eq!(p.mesh.faces.len(), 10, "one side for each span");
}

/// A line across it, and its own flat side.
#[test]
fn a_spline_and_a_line_make_an_outline() {
    let pts = vec![DVec2::new(0.0, 0.0), DVec2::new(15.0, 12.0), DVec2::new(35.0, 8.0), DVec2::new(50.0, 0.0)];
    let mut curves = spline_through(&[0, 1, 2, 3], false, 1);
    curves.push(SketchCurve::Line { id: 9, start_idx: 3, end_idx: 0 });
    let s = sketch(1, pts, curves);
    let want = area(&s) * 10.0;
    let p = extruded(s);
    near(p.mass_props.volume_mm3, want, 1e-4);
    assert_eq!(p.mesh.faces.len(), 6);
}

/// A line that crosses a ring cuts it in two; both halves together are the whole.
#[test]
fn a_line_splits_a_spline() {
    let mut pts = ring(8);
    pts.extend([DVec2::new(-50.0, 7.0), DVec2::new(50.0, 3.0)]);
    let whole = sketch(1, ring(8), spline_through(&(0..8).collect::<Vec<_>>(), true, 1));
    let mut curves = whole.curves.clone();
    curves.push(SketchCurve::Line { id: 20, start_idx: 8, end_idx: 9 });
    let s = sketch(1, pts, curves);
    assert_eq!(s.regions.len(), 2);
    let sum: f64 = s
        .regions
        .iter()
        .map(|r| {
            let mut e = extrude(9, 1, 10.0, ExtrudeMode::New);
            e.selected_regions = vec![RegionRef::new(1, r.index)];
            ok(vec![FeatureNode::Sketch(s.clone()), FeatureNode::Extrude(e)])[0].mass_props.volume_mm3
        })
        .sum();
    near(sum, area(&whole) * 10.0, 1e-3);
}

/// Faces keep their ids when a point of the spline moves.
#[test]
fn sides_keep_their_ids() {
    let ids = |r: f64| {
        let mut pts = ring(6);
        pts[2] *= r;
        let mut ids: Vec<u32> = extruded(sketch(1, pts, spline_through(&(0..6).collect::<Vec<_>>(), true, 1))).mesh.faces.iter().map(|f| f.face_id).collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(ids(1.0), ids(1.3));
}
