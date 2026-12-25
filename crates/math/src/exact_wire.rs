#![forbid(unsafe_code)]

use crate::polygon_tri::signed_polygon_area;
use crate::sketch_types::{SPLINE_CHORDS, SketchCurve, bezier_at, bezier_closest, bezier_part};
use glam::DVec2;
use serde::{Deserialize, Serialize};

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExactWireSeg2D {
    Line { p0: DVec2, p1: DVec2 },
    Arc { p_start: DVec2, p_mid: DVec2, p_end: DVec2 },
    FullCircle { center: DVec2, radius: f64, cw: bool },
    /// Cubic Bezier curve.
    Spline { control: [DVec2; 4] },
}

pub fn fit_exact_wire_loop(
    poly_ccw: &[DVec2],
    is_hole_cw: bool,
    points: &[DVec2],
    curves: &[SketchCurve],
    construction_curves: &[u32],
) -> Vec<ExactWireSeg2D> {
    if poly_ccw.len() < 3 { return Vec::new(); }

    let mut circle_defs: Vec<(DVec2, f64)> = Vec::new();
    let mut splines: Vec<[DVec2; 4]> = Vec::new();
    for curve in curves {
        if construction_curves.contains(&curve.id()) { continue; }
        match *curve {
            SketchCurve::Circle { center_idx, radius_mm, .. } => {
                if center_idx < points.len() && radius_mm > 1e-4 {
                    circle_defs.push((points[center_idx], radius_mm));
                }
            }
            SketchCurve::Arc { center_idx, .. } => {
                if let Some(r) = curve.radius(points)
                    && center_idx < points.len()
                    && r > 1e-4
                {
                    circle_defs.push((points[center_idx], r));
                }
            }
            SketchCurve::Line { .. } => {}
            SketchCurve::Spline { .. } => splines.extend(curve.bezier(points)),
        }
    }

    if poly_ccw.len() >= 16 {
        let poly_area = signed_polygon_area(poly_ccw).abs();
        for &(c, r) in &circle_defs {
            let area_diff = (poly_area - std::f64::consts::PI * r * r).abs();
            if area_diff <= 0.05 * r * r.max(1.0) {
                let all_close = poly_ccw.iter().all(|&p| ((p - c).length() - r).abs() <= 2.5e-2);
                if all_close {
                    return vec![ExactWireSeg2D::FullCircle { center: c, radius: r, cw: is_hole_cw }];
                }
            }
        }
    }

    let mut pts = poly_ccw.to_vec();
    if is_hole_cw {
        pts.reverse();
    }
    let n = pts.len();

    let mut edge_circle: Vec<Option<usize>> = vec![None; n];
    for i in 0..n {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        for (ci, &(c, r)) in circle_defs.iter().enumerate() {
            let da = ((a - c).length() - r).abs();
            let db = ((b - c).length() - r).abs();
            let chord = (b - a).length();
            if da <= 2.5e-2 && db <= 2.5e-2 && chord < 0.8 * r {
                edge_circle[i] = Some(ci);
                break;
            }
        }
    }

    // Edges on a spline span carry its number after those of the circles. The chord's middle tells
    // a span from a straight line between the same two points.
    let reach: Vec<f64> = splines.iter().map(|b| (0..SPLINE_CHORDS).map(|i| (bezier_at(b, (i + 1) as f64 / SPLINE_CHORDS as f64) - bezier_at(b, i as f64 / SPLINE_CHORDS as f64)).length()).fold(0.0, f64::max)).collect();
    for i in 0..n {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        for (si, s) in splines.iter().enumerate().filter(|_| edge_circle[i].is_none()) {
            let near = |p: DVec2| bezier_closest(s, p).1 <= 2.5e-2_f64.max(2e-3 * reach[si]);
            if (b - a).length() <= 1.01 * reach[si] + 1e-6 && near(a) && near(b) && near(0.5 * (a + b)) {
                edge_circle[i] = Some(circle_defs.len() + si);
                break;
            }
        }
    }

    // Rotate so index 0 is at a boundary between different circle tags (avoiding run wrap-around)
    if let Some(k) = (0..n).find(|&k| edge_circle[k] != edge_circle[(k + n - 1) % n]) {
        pts.rotate_left(k);
        edge_circle.rotate_left(k);
    }

    let mut out: Vec<ExactWireSeg2D> = Vec::new();
    let mut i = 0;
    while i < n {
        let cur_circ = edge_circle[i];
        let mut j = i + 1;
        while j < n && edge_circle[j] == cur_circ {
            j += 1;
        }
        let count = j - i;
        if let Some(si) = cur_circ.and_then(|c| c.checked_sub(circle_defs.len())) {
            let (a, b) = (pts[i], pts[j % n]);
            let part = |t: DVec2| bezier_closest(&splines[si], t).0;
            let mut control = bezier_part(&splines[si], part(a), part(b));
            (control[0], control[3]) = (a, b);
            out.push(ExactWireSeg2D::Spline { control });
        } else if let Some(ci) = cur_circ && count >= 2 {
            let (c, r) = circle_defs[ci];
            emit_arc_runs(&pts, i, j, c, r, &mut out);
        } else {
            for e in i..j {
                let a = pts[e];
                let b = pts[(e + 1) % n];
                out.push(ExactWireSeg2D::Line { p0: a, p1: b });
            }
        }
        i = j;
    }

    out
}

fn emit_arc_runs(pts: &[DVec2], start_idx: usize, end_idx: usize, c: DVec2, r: f64, out: &mut Vec<ExactWireSeg2D>) {
    let n = pts.len();
    let count = end_idx - start_idx;
    let mut total_sweep = 0.0;
    for k in start_idx..end_idx {
        let a = pts[k] - c;
        let b = pts[(k + 1) % n] - c;
        total_sweep += a.perp_dot(b).atan2(a.dot(b)).abs();
    }

    if total_sweep > 2.8 && count >= 4 {
        let mid = start_idx + count / 2;
        emit_sub_arc(pts, start_idx, mid, c, r, out);
        emit_sub_arc(pts, mid, end_idx, c, r, out);
    } else {
        emit_sub_arc(pts, start_idx, end_idx, c, r, out);
    }
}

fn emit_sub_arc(pts: &[DVec2], s: usize, e: usize, c: DVec2, r: f64, out: &mut Vec<ExactWireSeg2D>) {
    let n = pts.len();
    let p_start = pts[s];
    let p_end = pts[e % n];
    let mid_idx = s + (e - s) / 2;
    let v_mid = pts[mid_idx];
    let v_dir = v_mid - c;
    let p_mid = if v_dir.length_squared() > 1e-12 {
        c + v_dir.normalize() * r
    } else {
        v_mid
    };
    out.push(ExactWireSeg2D::Arc { p_start, p_mid, p_end });
}
