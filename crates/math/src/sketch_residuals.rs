#![forbid(unsafe_code)]

use crate::sketch_types::{
    DimensionKind, SketchConstraint, SketchCurve, measure_angle_between_lines_at, measure_dimension,
};
use glam::DVec2;
use std::collections::{HashSet, VecDeque};

pub fn are_pts_coincident(a: usize, b: usize, constraints: &[SketchConstraint]) -> bool {
    are_pts_coincident_with_distance(a, b, constraints, None)
}

pub fn are_pts_coincident_with_distance(
    a: usize,
    b: usize,
    constraints: &[SketchConstraint],
    points: Option<&[DVec2]>,
) -> bool {
    if a == b {
        return true;
    }
    if let Some(pts) = points
        && a < pts.len() && b < pts.len()
        && (pts[a] - pts[b]).length() < 0.05
    {
        return true;
    }

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(a);
    visited.insert(a);
    while let Some(curr) = queue.pop_front() {
        if curr == b {
            return true;
        }
        for c in constraints {
            if let SketchConstraint::Coincident { p0, p1 } = c {
                let next = if *p0 == curr {
                    Some(*p1)
                } else if *p1 == curr {
                    Some(*p0)
                } else {
                    None
                };
                if let Some(nb) = next
                    && visited.insert(nb)
                {
                    queue.push_back(nb);
                }
            }
        }
    }
    false
}

pub fn compute_single_constraint_residual(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraint: &SketchConstraint,
) -> f64 {
    compute_single_constraint_residual_with_all(points, curves, constraint, &[])
}

pub fn compute_single_constraint_residual_with_all(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraint: &SketchConstraint,
    all_constraints: &[SketchConstraint],
) -> f64 {
    match constraint {
        SketchConstraint::FixPoint { pt_idx, target_uv } => {
            if *pt_idx < points.len() { (points[*pt_idx] - *target_uv).length() } else { 0.0 }
        }
        SketchConstraint::FixCurve { .. } => 0.0,
        SketchConstraint::Coincident { p0, p1 } => {
            if *p0 < points.len() && *p1 < points.len() { (points[*p0] - points[*p1]).length() } else { 0.0 }
        }
        SketchConstraint::Concentric { curve_a, curve_b } => {
            let ca = curves.iter().find(|c| c.id() == *curve_a).and_then(|c| c.center_idx());
            let cb = curves.iter().find(|c| c.id() == *curve_b).and_then(|c| c.center_idx());
            if let (Some(a), Some(b)) = (ca, cb) && a < points.len() && b < points.len() {
                (points[a] - points[b]).length()
            } else { 0.0 }
        }
        SketchConstraint::Horizontal { p0, p1 } => {
            if *p0 < points.len() && *p1 < points.len() { (points[*p0].y - points[*p1].y).abs() } else { 0.0 }
        }
        SketchConstraint::Vertical { p0, p1 } => {
            if *p0 < points.len() && *p1 < points.len() { (points[*p0].x - points[*p1].x).abs() } else { 0.0 }
        }
        SketchConstraint::Parallel { curve_a, curve_b } => {
            let ca = curves.iter().find(|c| c.id() == *curve_a);
            let cb = curves.iter().find(|c| c.id() == *curve_b);
            if let (
                Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
            ) = (ca, cb) && *sa < points.len() && *ea < points.len() && *sb < points.len() && *eb < points.len() {
                let va = points[*ea] - points[*sa];
                let vb = points[*eb] - points[*sb];
                let la = va.length();
                let lb = vb.length();
                if la > 1e-9 && lb > 1e-9 {
                    let ua = va / la;
                    let ub = vb / lb;
                    (ua.perp_dot(ub) * 10.0).abs()
                } else { 0.0 }
            } else { 0.0 }
        }
        SketchConstraint::Midpoint { pt_idx, curve_id } => {
            if *pt_idx < points.len()
                && let Some(cv) = curves.iter().find(|c| c.id() == *curve_id)
            {
                match *cv {
                    SketchCurve::Line { start_idx, end_idx, .. } if start_idx < points.len() && end_idx < points.len() => {
                        let mid = 0.5 * (points[start_idx] + points[end_idx]);
                        (points[*pt_idx] - mid).length()
                    }
                    _ => 0.0,
                }
            } else { 0.0 }
        }
        SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
            point_on_curve_residual(points, curves, *pt_idx, *curve_id)
        }
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
            symmetric_residual(points, curves, *p0, *p1, *axis_curve_id)
        }
        SketchConstraint::Dimension { kind, value_mm, label_pos_uv, driven, .. } => {
            if *driven {
                0.0
            } else {
                match *kind {
                    DimensionKind::Angle { line_a, line_b } => {
                        measure_angle_between_lines_at(points, curves, line_a, line_b, Some(*label_pos_uv))
                            .map(|cur| (cur - *value_mm).abs())
                            .unwrap_or(0.0)
                    }
                    DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                        let ca = curves.iter().find(|cv| cv.id() == circle_a);
                        let cb = curves.iter().find(|cv| cv.id() == circle_b);
                        if let (Some(ca), Some(cb)) = (ca, cb)
                            && let (Some(ia), Some(ib)) = (ca.center_idx(), cb.center_idx())
                            && let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points))
                            && ia < points.len() && ib < points.len()
                        {
                            let d_center = (points[ib] - points[ia]).length();
                            let is_concentric = d_center < 1e-4 || ia == ib || all_constraints.iter().any(|c| match c {
                                SketchConstraint::Concentric { curve_a: a, curve_b: b } => {
                                    (*a == circle_a && *b == circle_b) || (*a == circle_b && *b == circle_a)
                                }
                                _ => false,
                            });
                            if is_concentric {
                                ((ra - rb).abs() - *value_mm).abs()
                            } else {
                                measure_dimension(*kind, points, curves).map(|cur| (cur - *value_mm).abs()).unwrap_or(0.0)
                            }
                        } else {
                            0.0
                        }
                    }
                    _ => measure_dimension(*kind, points, curves).map(|cur| (cur - *value_mm).abs()).unwrap_or(0.0),
                }
            }
        }
        SketchConstraint::Equal { curve_a, curve_b } => {
            let ca = curves.iter().find(|c| c.id() == *curve_a);
            let cb = curves.iter().find(|c| c.id() == *curve_b);
            if let (Some(ca), Some(cb)) = (ca, cb) {
                if let (
                    SketchCurve::Line { start_idx: sa, end_idx: ea, .. },
                    SketchCurve::Line { start_idx: sb, end_idx: eb, .. },
                ) = (*ca, *cb) && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len() {
                    ((points[ea] - points[sa]).length() - (points[eb] - points[sb]).length()).abs()
                } else if let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points)) {
                    (ra - rb).abs()
                } else { 0.0 }
            } else { 0.0 }
        }
        SketchConstraint::Tangent { curve_a, curve_b } => {
            let ca = curves.iter().find(|c| c.id() == *curve_a);
            let cb = curves.iter().find(|c| c.id() == *curve_b);
            if let (Some(ca), Some(cb)) = (ca, cb) { tangent_residual(points, ca, cb, all_constraints) } else { 0.0 }
        }
    }
}

pub fn compute_residuals(points: &[DVec2], curves: &[SketchCurve], constraints: &[SketchConstraint]) -> f64 {
    let mut max_res = 0.0f64;
    for curve in curves {
        if let SketchCurve::Arc { center_idx, start_idx, end_idx, .. } = *curve
            && center_idx < points.len() && start_idx < points.len() && end_idx < points.len()
        {
            let c = points[center_idx];
            let ps = points[start_idx];
            let pe = points[end_idx];
            let ds = (ps - c).length();
            let de = (pe - c).length();
            max_res = max_res.max((ds - de).abs());
        }
    }
    for constraint in constraints {
        let res = compute_single_constraint_residual_with_all(points, curves, constraint, constraints);
        max_res = max_res.max(res);
    }
    max_res
}

pub fn point_on_curve_residual(points: &[DVec2], curves: &[SketchCurve], pt_idx: usize, curve_id: u32) -> f64 {
    if pt_idx >= points.len() { return 0.0; }
    let pt = points[pt_idx];
    match curves.iter().find(|c| c.id() == curve_id) {
        Some(SketchCurve::Line { start_idx, end_idx, .. }) => {
            let (s, e) = (*start_idx, *end_idx);
            if s < points.len() && e < points.len() {
                let v = points[e] - points[s];
                let len = v.length();
                if len > 1e-9 {
                    let t = v / len;
                    let n = DVec2::new(-t.y, t.x);
                    (pt - points[s]).dot(n).abs()
                } else { 0.0 }
            } else { 0.0 }
        }
        Some(SketchCurve::Circle { center_idx, radius_mm, .. }) => {
            let (c, r) = (*center_idx, *radius_mm);
            if c < points.len() { ((pt - points[c]).length() - r).abs() } else { 0.0 }
        }
        Some(c @ SketchCurve::Spline { .. }) => c.bezier(points).map_or(0.0, |b| crate::sketch_types::bezier_closest(&b, pt).1),
        Some(SketchCurve::Arc { center_idx, .. }) if *center_idx < points.len() => {
            let r = curves.iter().find(|c| c.id() == curve_id).and_then(|cv| cv.radius(points)).unwrap_or(0.0);
            ((pt - points[*center_idx]).length() - r).abs()
        }
        _ => 0.0,
    }
}

pub fn symmetric_residual(points: &[DVec2], curves: &[SketchCurve], p0: usize, p1: usize, axis_curve_id: u32) -> f64 {
    if p0 >= points.len() || p1 >= points.len() { return 0.0; }
    if let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|c| c.id() == axis_curve_id) {
        let (sa, ea) = (*start_idx, *end_idx);
        if sa < points.len() && ea < points.len() {
            let a0 = points[sa];
            let v = points[ea] - a0;
            if v.length_squared() > 1e-18 {
                let t = v.normalize();
                let n = DVec2::new(-t.y, t.x);
                let r0 = points[p0] - 2.0 * (points[p0] - a0).dot(n) * n;
                return (points[p1] - r0).length();
            }
        }
    }
    0.0
}

/// How far a spline and another curve are from meeting smoothly at the end they share
/// (signed; 10 = at a right angle). `None`: neither is a spline, or they share no end.
pub fn spline_tangency(points: &[DVec2], ca: &SketchCurve, cb: &SketchCurve, constraints: &[SketchConstraint]) -> Option<f64> {
    if ![ca, cb].iter().any(|c| matches!(c, SketchCurve::Spline { .. })) {
        return None;
    }
    let (a, b) = (ca.end_directions(points)?, cb.end_directions(points)?);
    a.iter().flat_map(|x| b.iter().map(move |y| (x, y)))
        .find(|(x, y)| are_pts_coincident_with_distance(x.0, y.0, constraints, Some(points)))
        .map(|(x, y)| x.1.perp_dot(y.1) * 10.0)
}

pub fn tangent_residual(points: &[DVec2], ca: &SketchCurve, cb: &SketchCurve, constraints: &[SketchConstraint]) -> f64 {
    if let Some(r) = spline_tangency(points, ca, cb, constraints) {
        return r.abs();
    }
    let (line, circ) = match (ca, cb) {
        (SketchCurve::Line { .. }, _) => (ca, cb),
        (_, SketchCurve::Line { .. }) => (cb, ca),
        _ => {
            if let (Some(ia), Some(ib)) = (ca.center_idx(), cb.center_idx())
                && let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points))
                && ia < points.len() && ib < points.len()
            {
                // Check if both are arcs sharing an endpoint
                if let (
                    SketchCurve::Arc { start_idx: sa, end_idx: ea, .. },
                    SketchCurve::Arc { start_idx: sb, end_idx: eb, .. },
                ) = (*ca, *cb) {
                    let shared = if are_pts_coincident_with_distance(sa, sb, constraints, Some(points))
                        || are_pts_coincident_with_distance(sa, eb, constraints, Some(points)) {
                        Some(sa)
                    } else if are_pts_coincident_with_distance(ea, sb, constraints, Some(points))
                        || are_pts_coincident_with_distance(ea, eb, constraints, Some(points)) {
                        Some(ea)
                    } else {
                        None
                    };
                    if let Some(p_tan) = shared
                        && p_tan < points.len()
                    {
                        let rad_a = points[p_tan] - points[ia];
                        let rad_b = points[p_tan] - points[ib];
                        let la = rad_a.length();
                        let lb = rad_b.length();
                        if la > 1e-9 && lb > 1e-9 {
                            let ua = rad_a / la;
                            let ub = rad_b / lb;
                            return (ua.perp_dot(ub) * 10.0).abs();
                        }
                    }
                }
                let d = (points[ib] - points[ia]).length();
                let (d_ext, d_int) = (ra + rb, (ra - rb).abs());
                let target = if (d - d_ext).abs() <= (d - d_int).abs() { d_ext } else { d_int };
                return (d - target).abs();
            }
            return 0.0;
        }
    };
    if let SketchCurve::Line { start_idx: s, end_idx: e, .. } = *line
        && s < points.len() && e < points.len()
    {
        if let SketchCurve::Arc { center_idx: c_idx, start_idx: as_, end_idx: ae, .. } = *circ
            && c_idx < points.len() && as_ < points.len() && ae < points.len()
        {
            let shared = if are_pts_coincident_with_distance(s, as_, constraints, Some(points))
                || are_pts_coincident_with_distance(e, as_, constraints, Some(points)) {
                Some(as_)
            } else if are_pts_coincident_with_distance(s, ae, constraints, Some(points))
                || are_pts_coincident_with_distance(e, ae, constraints, Some(points)) {
                Some(ae)
            } else {
                None
            };
            if let Some(p_tan) = shared {
                let rad = points[p_tan] - points[c_idx];
                let lv = points[e] - points[s];
                let lv_len = lv.length();
                let rad_len = rad.length();
                if lv_len > 1e-9 && rad_len > 1e-9 {
                    let u_line = lv / lv_len;
                    let u_rad = rad / rad_len;
                    return (u_line.dot(u_rad) * 10.0).abs();
                }
            }
        }

        if let Some(c_idx) = circ.center_idx()
            && let Some(r) = circ.radius(points)
            && c_idx < points.len()
        {
            let v = points[e] - points[s];
            let len = v.length();
            if len > 1e-9 {
                let t = v / len;
                let n = DVec2::new(-t.y, t.x);
                let dist = (points[c_idx] - points[s]).dot(n);
                return (dist.abs() - r).abs();
            }
        }
    }
    0.0
}
