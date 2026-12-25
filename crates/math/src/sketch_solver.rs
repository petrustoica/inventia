#![forbid(unsafe_code)]

use glam::DVec2;
use serde::{Deserialize, Serialize};

pub use crate::sketch_residuals::{
    spline_tangency,
    are_pts_coincident, are_pts_coincident_with_distance, compute_residuals,
    compute_single_constraint_residual, point_on_curve_residual, symmetric_residual, tangent_residual,
};
pub use crate::sketch_types::{
    SPLINE_CHORDS, bezier_at, bezier_closest, bezier_part, spline_through,
    DimensionKind, SketchConstraint, SketchCurve, is_curve_fixed, is_point_fixed, measure_angle_between_lines_at,
    measure_dimension,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntityConstraintStatus {
    UnderConstrained,
    FullyConstrained,
    OverConstrained,
}

/// Solves the sketch in place. The solve is guarded: if it produces non-finite values,
/// exploded coordinates, or a constraint residual clearly worse than the starting state,
/// the last good state (the input) is restored and its residual is returned.
pub fn solve_sketch_constraints(
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    max_iters: usize,
) -> f64 {
    solve_guarded(points, curves, constraints, |p, c| solve_sketch_core(p, c, constraints, &[], max_iters, None))
}

/// Interactive drag solve. Same divergence guard as [`solve_sketch_constraints`]: a drag that
/// cannot be satisfied leaves the sketch at its previous (last good) state instead of exploding it.
pub fn solve_sketch_with_drag(
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    dragged_pts: &[(usize, DVec2)],
    max_iters: usize,
) -> f64 {
    let finite_drags: Vec<(usize, DVec2)> =
        dragged_pts.iter().copied().filter(|(i, t)| *i < points.len() && t.is_finite()).collect();
    solve_guarded(points, curves, constraints, |p, c| {
        if !finite_drags.is_empty() {
            solve_sketch_core(p, c, constraints, &finite_drags, max_iters, None);
            solve_sketch_core(p, c, constraints, &[], 25, None)
        } else {
            solve_sketch_core(p, c, constraints, &[], max_iters, None)
        }
    })
}

/// Re-solve after fixed inputs (projected external references) were moved from
/// `previous_points`/`previous_curves` to their current coordinates. Which side of a line a point
/// sits on, and similar orientation choices, are taken from the previous state so that a
/// reference jumping across dependent geometry drags that geometry along instead of mirroring it.
pub fn solve_sketch_after_reference_update(
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    previous_points: &[DVec2],
    previous_curves: &[SketchCurve],
    max_iters: usize,
) -> f64 {
    solve_guarded(points, curves, constraints, |p, c| {
        solve_sketch_core(p, c, constraints, &[], max_iters, Some((previous_points, previous_curves)))
    })
}

/// Coordinates beyond this magnitude (mm) are treated as a diverged solve.
const EXPLODED_COORD_MM: f64 = 1.0e7;

fn sketch_state_is_sane(points: &[DVec2], curves: &[SketchCurve]) -> bool {
    points.iter().all(|p| p.is_finite() && p.x.abs() < EXPLODED_COORD_MM && p.y.abs() < EXPLODED_COORD_MM)
        && curves.iter().all(|c| match *c {
            SketchCurve::Circle { radius_mm, .. } => radius_mm.is_finite() && radius_mm.abs() < EXPLODED_COORD_MM,
            _ => true,
        })
}

fn solve_guarded(
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    solve: impl FnOnce(&mut [DVec2], &mut [SketchCurve]) -> f64,
) -> f64 {
    // Never let a single poisoned coordinate (NaN/inf) poison the whole Jacobian.
    for p in points.iter_mut() {
        if !p.is_finite() {
            *p = DVec2::ZERO;
        }
    }
    for c in curves.iter_mut() {
        if let SketchCurve::Circle { radius_mm, .. } = c
            && (!radius_mm.is_finite() || *radius_mm <= 0.0)
        {
            *radius_mm = 1.0;
        }
    }
    let backup_pts = points.to_vec();
    let backup_curves = curves.to_vec();
    let r0 = compute_residuals(points, curves, constraints);
    let r = solve(points, curves);
    let diverged = !r.is_finite()
        || !sketch_state_is_sane(points, curves)
        || (r0.is_finite() && r > (2.0 * r0).max(r0 + 1e-3));
    if diverged {
        points.copy_from_slice(&backup_pts);
        curves.copy_from_slice(&backup_curves);
        return if r0.is_finite() { r0 } else { f64::INFINITY };
    }
    r
}

pub fn would_constraint_overconstrain(
    points: &[DVec2],
    curves: &[SketchCurve],
    existing: &[SketchConstraint],
    candidate: SketchConstraint,
) -> bool {
    if let SketchConstraint::Dimension { kind: cand_kind, driven: false, .. } = &candidate {
        for ex in existing {
            if let SketchConstraint::Dimension { kind: ex_kind, driven: false, .. } = ex
                && are_dimension_kinds_equivalent(*cand_kind, *ex_kind)
            {
                return true;
            }
        }
    }

    let mut test_pts = points.to_vec();
    let mut test_curves = curves.to_vec();
    solve_sketch_constraints(&mut test_pts, &mut test_curves, existing, 50);
    let base_res = compute_residuals(&test_pts, &test_curves, existing);

    let mut cand = candidate;
    if let SketchConstraint::Dimension { value_mm, .. } = &mut cand {
        *value_mm += 0.37;
    }
    let mut with_cand = existing.to_vec();
    with_cand.push(cand);
    solve_sketch_constraints(&mut test_pts, &mut test_curves, &with_cand, 50);
    let new_res = compute_residuals(&test_pts, &test_curves, &with_cand);

    new_res > base_res + 1e-3 && new_res > 2e-3
}

fn has_radius_driving_constraint(curve_id: u32, constraints: &[SketchConstraint]) -> bool {
    constraints.iter().any(|c| match c {
        SketchConstraint::Dimension {
            kind: DimensionKind::Radius { curve_id: cid } | DimensionKind::Diameter { curve_id: cid },
            driven: false,
            ..
        } => *cid == curve_id,
        SketchConstraint::Equal { curve_a, curve_b } => *curve_a == curve_id || *curve_b == curve_id,
        SketchConstraint::Dimension {
            kind: DimensionKind::CircleCircleDistance { circle_a, circle_b, .. },
            driven: false,
            ..
        } => *circle_a == curve_id || *circle_b == curve_id,
        _ => false,
    })
}

fn are_dimension_kinds_equivalent(a: DimensionKind, b: DimensionKind) -> bool {
    match (a, b) {
        (DimensionKind::Horizontal { p0: a0, p1: a1 }, DimensionKind::Horizontal { p0: b0, p1: b1 })
        | (DimensionKind::Vertical { p0: a0, p1: a1 }, DimensionKind::Vertical { p0: b0, p1: b1 })
        | (DimensionKind::Direct { p0: a0, p1: a1 }, DimensionKind::Direct { p0: b0, p1: b1 }) => {
            (a0 == b0 && a1 == b1) || (a0 == b1 && a1 == b0)
        }
        (DimensionKind::Diameter { curve_id: ca }, DimensionKind::Diameter { curve_id: cb })
        | (DimensionKind::Radius { curve_id: ca }, DimensionKind::Radius { curve_id: cb })
        | (DimensionKind::Diameter { curve_id: ca }, DimensionKind::Radius { curve_id: cb })
        | (DimensionKind::Radius { curve_id: ca }, DimensionKind::Diameter { curve_id: cb }) => {
            ca == cb
        }
        (
            DimensionKind::LineLineDistance { line_a: a1, line_b: a2 },
            DimensionKind::LineLineDistance { line_a: b1, line_b: b2 },
        ) => (a1 == b1 && a2 == b2) || (a1 == b2 && a2 == b1),
        (
            DimensionKind::LinePointDistance { line_id: la, pt_idx: pa },
            DimensionKind::LinePointDistance { line_id: lb, pt_idx: pb },
        ) => la == lb && pa == pb,
        (
            DimensionKind::CircleLineDistance { circle_id: ca, line_id: la, circle_anchor: aa },
            DimensionKind::CircleLineDistance { circle_id: cb, line_id: lb, circle_anchor: ab },
        ) => ca == cb && la == lb && aa == ab,
        (
            DimensionKind::CirclePointDistance { circle_id: ca, pt_idx: pa, circle_anchor: aa },
            DimensionKind::CirclePointDistance { circle_id: cb, pt_idx: pb, circle_anchor: ab },
        ) => ca == cb && pa == pb && aa == ab,
        (
            DimensionKind::CircleCircleDistance { circle_a: a1, circle_b: a2, anchor_a: aa1, anchor_b: aa2 },
            DimensionKind::CircleCircleDistance { circle_a: b1, circle_b: b2, anchor_a: ba1, anchor_b: ba2 },
        ) => (a1 == b1 && a2 == b2 && aa1 == ba1 && aa2 == ba2) || (a1 == b2 && a2 == b1 && aa1 == ba2 && aa2 == ba1),
        (
            DimensionKind::Angle { line_a: a1, line_b: a2 },
            DimensionKind::Angle { line_a: b1, line_b: b2 },
        ) => (a1 == b1 && a2 == b2) || (a1 == b2 && a2 == b1),
        _ => false,
    }
}

#[derive(Clone, Debug)]
struct SolverContext {
    dim_signs: Vec<f64>,
    tangent_line_circ_signs: Vec<f64>,
    tangent_circ_circ_ext: Vec<bool>,
    init_circle_radii: Vec<(u32, f64)>,
}

impl SolverContext {
    fn new(points: &[DVec2], curves: &[SketchCurve], constraints: &[SketchConstraint]) -> Self {
        let mut dim_signs = Vec::with_capacity(constraints.len());
        let mut tangent_line_circ_signs = Vec::with_capacity(constraints.len());
        let mut tangent_circ_circ_ext = Vec::with_capacity(constraints.len());
        let mut init_circle_radii = Vec::with_capacity(curves.len());

        for c in curves {
            if let SketchCurve::Circle { id, radius_mm, .. } = *c {
                init_circle_radii.push((id, radius_mm));
            }
        }

        for c in constraints {
            match c {
                SketchConstraint::Dimension { kind, .. } => {
                    let sgn = match *kind {
                        DimensionKind::Horizontal { p0, p1 } => {
                            if p0 < points.len() && p1 < points.len() && points[p1].x >= points[p0].x { 1.0 } else { -1.0 }
                        }
                        DimensionKind::Vertical { p0, p1 } => {
                            if p0 < points.len() && p1 < points.len() && points[p1].y >= points[p0].y { 1.0 } else { -1.0 }
                        }
                        DimensionKind::LinePointDistance { line_id, pt_idx } => {
                            if let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|cv| cv.id() == line_id) {
                                let (s, e) = (*start_idx, *end_idx);
                                if s < points.len() && e < points.len() && pt_idx < points.len() {
                                    let t = (points[e] - points[s]).normalize_or_zero();
                                    let n = DVec2::new(-t.y, t.x);
                                    if (points[pt_idx] - points[s]).dot(n) >= 0.0 { 1.0 } else { -1.0 }
                                } else { 1.0 }
                            } else { 1.0 }
                        }
                        DimensionKind::LineLineDistance { line_a, line_b } => {
                            let ca = curves.iter().find(|cv| cv.id() == line_a);
                            let cb = curves.iter().find(|cv| cv.id() == line_b);
                            if let (
                                Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                                Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                            ) = (ca.copied(), cb.copied()) && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len()
                            {
                                let ta = (points[ea] - points[sa]).normalize_or_zero();
                                let na = DVec2::new(-ta.y, ta.x);
                                let mid_b = 0.5 * (points[sb] + points[eb]);
                                if (mid_b - points[sa]).dot(na) >= 0.0 { 1.0 } else { -1.0 }
                            } else { 1.0 }
                        }
                        _ => 1.0,
                    };
                    dim_signs.push(sgn);
                }
                SketchConstraint::Tangent { curve_a, curve_b } => {
                    let ca = curves.iter().find(|cv| cv.id() == *curve_a);
                    let cb = curves.iter().find(|cv| cv.id() == *curve_b);
                    let (line, circ) = match (ca, cb) {
                        (Some(l @ SketchCurve::Line { .. }), Some(c)) => (l, c),
                        (Some(c), Some(l @ SketchCurve::Line { .. })) => (l, c),
                        _ => {
                            if let (Some(ca_c), Some(cb_c)) = (ca, cb)
                                && let (Some(ia), Some(ib)) = (ca_c.center_idx(), cb_c.center_idx())
                                && let (Some(ra), Some(rb)) = (ca_c.radius(points), cb_c.radius(points))
                                && ia < points.len() && ib < points.len()
                            {
                                let d = (points[ib] - points[ia]).length();
                                let is_ext = (d - (ra + rb)).abs() <= (d - (ra - rb).abs()).abs();
                                tangent_circ_circ_ext.push(is_ext);
                            } else {
                                tangent_circ_circ_ext.push(true);
                            }
                            tangent_line_circ_signs.push(1.0);
                            continue;
                        }
                    };
                    tangent_circ_circ_ext.push(true);
                    if let SketchCurve::Line { start_idx: s, end_idx: e, .. } = *line
                        && let Some(c_idx) = circ.center_idx()
                        && s < points.len() && e < points.len() && c_idx < points.len()
                    {
                        let t = (points[e] - points[s]).normalize_or_zero();
                        let n = DVec2::new(-t.y, t.x);
                        let sgn = if (points[c_idx] - points[s]).dot(n) >= 0.0 { 1.0 } else { -1.0 };
                        tangent_line_circ_signs.push(sgn);
                    } else {
                        tangent_line_circ_signs.push(1.0);
                    }
                }
                _ => {}
            }
        }

        Self {
            dim_signs,
            tangent_line_circ_signs,
            tangent_circ_circ_ext,
            init_circle_radii,
        }
    }
}

fn solve_sketch_core(
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    dragged_pts: &[(usize, DVec2)],
    max_iters: usize,
    orientation_ref: Option<(&[DVec2], &[SketchCurve])>,
) -> f64 {
    for c in constraints {
        if let SketchConstraint::FixPoint { pt_idx, target_uv } = c
            && *pt_idx < points.len()
            && target_uv.is_finite()
        {
            points[*pt_idx] = *target_uv;
        }
    }

    // Side/orientation choices (signed distances, tangency side) are taken from the reference
    // state when given, so a jump of fixed inputs cannot flip which side geometry sits on.
    let ctx = match orientation_ref {
        Some((rp, rc)) if rp.len() == points.len() && rc.len() == curves.len() => SolverContext::new(rp, rc, constraints),
        _ => SolverContext::new(points, curves, constraints),
    };
    let (point_dof, circle_dof, n_dofs) = build_dof_layout(points, curves, constraints);

    if n_dofs == 0 {
        return compute_residuals(points, curves, constraints);
    }

    let mut x = pack_x(points, curves, &point_dof, &circle_dof, n_dofs);

    let x_start = x.clone();
    let iters = max_iters.clamp(10, 300);
    let step = if dragged_pts.is_empty() { 15.0 } else { 5.0 };
    let lm = LmLayout { point_dof: &point_dof, circle_dof: &circle_dof, n_dofs };
    // Phase 1: hard constraints + soft regularisers (radius retention springs, drag springs).
    run_levenberg_marquardt(&mut x, &lm, points, curves, constraints, dragged_pts, &ctx, iters, true, step);
    // Phase 2: the soft springs must never compete with hard constraints. If they left a
    // residual (e.g. a construction circle's retention spring fighting a dimension), polish
    // with the hard constraints only, starting from the regularised solution.
    if dragged_pts.is_empty() {
        unpack_x(&x, &point_dof, &circle_dof, points, curves);
        let (_, hard_res) = eval_residual_vec(points, curves, constraints, &[], &ctx, false);
        if hard_res > 1e-8 {
            run_levenberg_marquardt(&mut x, &lm, points, curves, constraints, &[], &ctx, iters, false, step);
        }
        // Phase 3: a dimension changed by metres is out of reach of 15 mm steps. Try again from
        // the start with steps as long as the error; the closer result wins.
        unpack_x(&x, &point_dof, &circle_dof, points, curves);
        let (_, near_res) = eval_residual_vec(points, curves, constraints, &[], &ctx, false);
        if near_res > 1e-6 {
            let mut far = x_start.clone();
            unpack_x(&far, &point_dof, &circle_dof, points, curves);
            let (_, start_res) = eval_residual_vec(points, curves, constraints, &[], &ctx, false);
            if start_res.is_finite() && start_res > step {
                run_levenberg_marquardt(&mut far, &lm, points, curves, constraints, &[], &ctx, 100, false, 2.0 * start_res);
                unpack_x(&far, &point_dof, &circle_dof, points, curves);
                let (_, far_res) = eval_residual_vec(points, curves, constraints, &[], &ctx, false);
                if far_res < near_res {
                    x = far;
                }
            }
        }
    }

    unpack_x(&x, &point_dof, &circle_dof, points, curves);

    // Exact post-projection pass:
    // 1. Coincident snap (respecting is_point_fixed)
    for _ in 0..3 {
        for c in constraints {
            if let SketchConstraint::Coincident { p0, p1 } = c {
                let (p0, p1) = (*p0, *p1);
                if p0 < points.len() && p1 < points.len() {
                    let f0 = is_point_fixed(p0, curves, constraints);
                    let f1 = is_point_fixed(p1, curves, constraints);
                    if f0 && !f1 {
                        points[p1] = points[p0];
                    } else if f1 && !f0 {
                        points[p0] = points[p1];
                    } else if !f0 && !f1 {
                        let avg = 0.5 * (points[p0] + points[p1]);
                        points[p0] = avg;
                        points[p1] = avg;
                    }
                }
            }
        }
    }

    // 2. Midpoint snap (respecting is_point_fixed)
    for c in constraints {
        if let SketchConstraint::Midpoint { pt_idx, curve_id } = c {
            let pt_idx = *pt_idx;
            if pt_idx < points.len() && !is_point_fixed(pt_idx, curves, constraints)
                && let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|cv| cv.id() == *curve_id)
                && *start_idx < points.len() && *end_idx < points.len()
            {
                points[pt_idx] = 0.5 * (points[*start_idx] + points[*end_idx]);
            }
        }
    }

    // 3. Arc perpendicular bisector projection (guarantees ||Ps - C|| == ||Pe - C|| to machine precision)
    for curve in curves.iter() {
        if let SketchCurve::Arc { center_idx, start_idx, end_idx, .. } = *curve
            && center_idx < points.len() && start_idx < points.len() && end_idx < points.len()
            && !is_point_fixed(center_idx, curves, constraints)
        {
            let ps = points[start_idx];
            let pe = points[end_idx];
            let chord = pe - ps;
            if chord.length_squared() > 1e-12 {
                let u = chord.normalize();
                let mid = 0.5 * (ps + pe);
                points[center_idx] -= u * (points[center_idx] - mid).dot(u);
            }
        }
    }

    compute_residuals(points, curves, constraints)
}

/// Maps every free solver variable to an index: 2 per non-fixed point, 1 per non-fixed circle radius.
fn build_dof_layout(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraints: &[SketchConstraint],
) -> (Vec<Option<usize>>, Vec<Option<usize>>, usize) {
    let mut point_dof: Vec<Option<usize>> = vec![None; points.len()];
    let mut n_dofs = 0;
    for (i, dof) in point_dof.iter_mut().enumerate() {
        if !is_point_fixed(i, curves, constraints) {
            *dof = Some(n_dofs);
            n_dofs += 2;
        }
    }
    let mut circle_dof: Vec<Option<usize>> = vec![None; curves.len()];
    for (ci, curve) in curves.iter().enumerate() {
        if let SketchCurve::Circle { id, .. } = *curve
            && !is_curve_fixed(id, constraints)
        {
            circle_dof[ci] = Some(n_dofs);
            n_dofs += 1;
        }
    }
    (point_dof, circle_dof, n_dofs)
}

fn pack_x(
    points: &[DVec2],
    curves: &[SketchCurve],
    point_dof: &[Option<usize>],
    circle_dof: &[Option<usize>],
    n_dofs: usize,
) -> Vec<f64> {
    let mut x = vec![0.0; n_dofs];
    for (i, p) in points.iter().enumerate() {
        if let Some(idx) = point_dof[i] {
            x[idx] = p.x;
            x[idx + 1] = p.y;
        }
    }
    for (ci, curve) in curves.iter().enumerate() {
        if let Some(idx) = circle_dof[ci]
            && let SketchCurve::Circle { radius_mm, .. } = *curve
        {
            x[idx] = radius_mm;
        }
    }
    x
}

fn unpack_x(
    x: &[f64],
    point_dof: &[Option<usize>],
    circle_dof: &[Option<usize>],
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
) {
    for i in 0..points.len() {
        if let Some(idx) = point_dof[i] {
            points[i].x = x[idx];
            points[i].y = x[idx + 1];
        }
    }
    for (ci, curve) in curves.iter_mut().enumerate() {
        if let Some(idx) = circle_dof[ci]
            && let SketchCurve::Circle { radius_mm, .. } = curve
        {
            *radius_mm = x[idx].max(0.05);
        }
    }
}

struct LmLayout<'a> {
    point_dof: &'a [Option<usize>],
    circle_dof: &'a [Option<usize>],
    n_dofs: usize,
}

/// Central-difference Jacobian of the residual vector, returned column-major (`cols[j][i]`).
/// Rows whose count changes under perturbation (degenerate geometry toggling a residual on/off)
/// get a zero derivative instead of indexing out of bounds.
#[allow(clippy::too_many_arguments)]
fn residual_jacobian(
    x: &mut [f64],
    lm: &LmLayout<'_>,
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    dragged_pts: &[(usize, DVec2)],
    ctx: &SolverContext,
    soft: bool,
    m: usize,
) -> Vec<Vec<f64>> {
    let mut j_cols = vec![vec![0.0; m]; lm.n_dofs];
    for (j, col) in j_cols.iter_mut().enumerate() {
        let orig = x[j];
        let h = 1e-7 * orig.abs().max(1.0);
        x[j] = orig + h;
        unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
        let (r_p, _) = eval_residual_vec(points, curves, constraints, dragged_pts, ctx, soft);
        x[j] = orig - h;
        unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
        let (r_m, _) = eval_residual_vec(points, curves, constraints, dragged_pts, ctx, soft);
        x[j] = orig;
        if r_p.len() == m && r_m.len() == m {
            for i in 0..m {
                let d = (r_p[i] - r_m[i]) / (2.0 * h);
                col[i] = if d.is_finite() { d } else { 0.0 };
            }
        }
    }
    unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
    j_cols
}

#[allow(clippy::too_many_arguments)]
fn run_levenberg_marquardt(
    x: &mut Vec<f64>,
    lm: &LmLayout<'_>,
    points: &mut [DVec2],
    curves: &mut [SketchCurve],
    constraints: &[SketchConstraint],
    dragged_pts: &[(usize, DVec2)],
    ctx: &SolverContext,
    iters: usize,
    soft: bool,
    max_coord_step: f64,
) {
    let n = lm.n_dofs;
    let mut lambda = 1e-4;

    for _ in 0..iters {
        unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
        let (r_0, max_geo_res) = eval_residual_vec(points, curves, constraints, dragged_pts, ctx, soft);
        if dragged_pts.is_empty() && max_geo_res < 1e-9 {
            break;
        }
        let m = r_0.len();
        if m == 0 || r_0.iter().any(|v| !v.is_finite()) {
            break;
        }

        let j_cols = residual_jacobian(x, lm, points, curves, constraints, dragged_pts, ctx, soft, m);

        // J^T J and J^T r
        let mut jtj = vec![0.0; n * n];
        let mut jtr = vec![0.0; n];
        for j in 0..n {
            let col_j = &j_cols[j];
            jtr[j] = col_j.iter().zip(&r_0).map(|(a, b)| a * b).sum();
            for k in j..n {
                let s: f64 = col_j.iter().zip(&j_cols[k]).map(|(a, b)| a * b).sum();
                jtj[j * n + k] = s;
                jtj[k * n + j] = s;
            }
        }

        let mut a = jtj;
        for j in 0..n {
            // Marquardt scaling keeps the damping meaningful for badly scaled columns.
            a[j * n + j] += lambda * (1.0 + a[j * n + j]);
        }
        let rhs: Vec<f64> = jtr.iter().map(|v| -v).collect();

        let step = solve_linear_system_dense(a, rhs, n).filter(|d| d.iter().all(|v| v.is_finite()));
        if let Some(mut delta) = step {
            let max_abs = delta.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            if max_abs > max_coord_step {
                let factor = max_coord_step / max_abs;
                for val in &mut delta {
                    *val *= factor;
                }
            }

            let x_cand: Vec<f64> = x.iter().zip(&delta).map(|(a, b)| a + b).collect();
            unpack_x(&x_cand, lm.point_dof, lm.circle_dof, points, curves);
            let (r_cand, cand_max_res) = eval_residual_vec(points, curves, constraints, dragged_pts, ctx, soft);
            let cost_0 = 0.5 * r_0.iter().map(|v| v * v).sum::<f64>();
            let cost_cand = 0.5 * r_cand.iter().map(|v| v * v).sum::<f64>();

            if cost_cand.is_finite() && cost_cand < cost_0 {
                *x = x_cand;
                lambda = (lambda * 0.3).max(1e-12);
                if dragged_pts.is_empty() && cand_max_res < 1e-9 {
                    break;
                }
                if !dragged_pts.is_empty() && cand_max_res < 1e-6 && max_abs < 1e-3 {
                    break;
                }
                // Stagnation: the step no longer changes anything meaningful.
                if max_abs < 1e-13 {
                    break;
                }
            } else {
                unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
                lambda *= 8.0;
                if lambda > 1e10 {
                    break;
                }
            }
        } else {
            lambda *= 8.0;
            if lambda > 1e10 {
                break;
            }
        }
    }
    unpack_x(x, lm.point_dof, lm.circle_dof, points, curves);
}

pub fn solve_linear_system_dense(mut a: Vec<f64>, mut b: Vec<f64>, n: usize) -> Option<Vec<f64>> {
    for k in 0..n {
        let mut max_val = 0.0;
        let mut pivot = k;
        for i in k..n {
            let val = a[i * n + k].abs();
            if val > max_val {
                max_val = val;
                pivot = i;
            }
        }
        if max_val < 1e-14 {
            return None;
        }
        if pivot != k {
            for j in 0..n {
                a.swap(k * n + j, pivot * n + j);
            }
            b.swap(k, pivot);
        }
        let akk = a[k * n + k];
        for i in (k + 1)..n {
            let factor = a[i * n + k] / akk;
            a[i * n + k] = 0.0;
            for j in (k + 1)..n {
                a[i * n + j] -= factor * a[k * n + j];
            }
            b[i] -= factor * b[k];
        }
    }
    let mut x = vec![0.0; n];
    for k in (0..n).rev() {
        let mut sum = 0.0;
        for j in (k + 1)..n {
            sum += a[k * n + j] * x[j];
        }
        x[k] = (b[k] - sum) / a[k * n + k];
    }
    Some(x)
}

fn eval_residual_vec(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraints: &[SketchConstraint],
    dragged_pts: &[(usize, DVec2)],
    ctx: &SolverContext,
    soft: bool,
) -> (Vec<f64>, f64) {
    let mut r_vec = Vec::new();
    let mut max_geo_res = 0.0f64;
    let w_geo = if dragged_pts.is_empty() { 1.0 } else { 10.0 };

    // Arc Equal-Radius Invariant
    for curve in curves {
        if let SketchCurve::Arc { center_idx, start_idx, end_idx, .. } = *curve
            && center_idx < points.len() && start_idx < points.len() && end_idx < points.len()
        {
            let c = points[center_idx];
            let ps = points[start_idx];
            let pe = points[end_idx];
            let ds = (ps - c).length();
            let de = (pe - c).length();
            let unweighted = (ds - de).abs();
            max_geo_res = max_geo_res.max(unweighted);
            r_vec.push(w_geo * 2.0 * (ds - de));
        }
    }

    let mut dim_idx = 0;
    let mut tan_idx = 0;

    for constraint in constraints {
        match constraint {
            SketchConstraint::FixPoint { pt_idx, target_uv } => {
                if *pt_idx < points.len() {
                    let err = (points[*pt_idx] - *target_uv).length();
                    max_geo_res = max_geo_res.max(err);
                    r_vec.push(w_geo * 2.0 * (points[*pt_idx].x - target_uv.x));
                    r_vec.push(w_geo * 2.0 * (points[*pt_idx].y - target_uv.y));
                }
            }
            SketchConstraint::FixCurve { .. } => {}
            SketchConstraint::Coincident { p0, p1 } => {
                if *p0 < points.len() && *p1 < points.len() {
                    let dx = points[*p0].x - points[*p1].x;
                    let dy = points[*p0].y - points[*p1].y;
                    let err = (dx * dx + dy * dy).sqrt();
                    max_geo_res = max_geo_res.max(err);
                    r_vec.push(w_geo * 2.0 * dx);
                    r_vec.push(w_geo * 2.0 * dy);
                }
            }
            SketchConstraint::Concentric { curve_a, curve_b } => {
                let ca = curves.iter().find(|c| c.id() == *curve_a).and_then(|c| c.center_idx());
                let cb = curves.iter().find(|c| c.id() == *curve_b).and_then(|c| c.center_idx());
                if let (Some(a), Some(b)) = (ca, cb) && a < points.len() && b < points.len() {
                    let dx = points[a].x - points[b].x;
                    let dy = points[a].y - points[b].y;
                    let err = (dx * dx + dy * dy).sqrt();
                    max_geo_res = max_geo_res.max(err);
                    r_vec.push(w_geo * 2.0 * dx);
                    r_vec.push(w_geo * 2.0 * dy);
                }
            }
            SketchConstraint::Horizontal { p0, p1 } => {
                if *p0 < points.len() && *p1 < points.len() {
                    let dy = points[*p0].y - points[*p1].y;
                    max_geo_res = max_geo_res.max(dy.abs());
                    r_vec.push(w_geo * dy);
                }
            }
            SketchConstraint::Vertical { p0, p1 } => {
                if *p0 < points.len() && *p1 < points.len() {
                    let dx = points[*p0].x - points[*p1].x;
                    max_geo_res = max_geo_res.max(dx.abs());
                    r_vec.push(w_geo * dx);
                }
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
                        let res = ua.perp_dot(ub) * 10.0;
                        max_geo_res = max_geo_res.max(res.abs());
                        r_vec.push(w_geo * res);
                    }
                }
            }
            SketchConstraint::Midpoint { pt_idx, curve_id } => {
                if *pt_idx < points.len()
                    && let Some(cv) = curves.iter().find(|c| c.id() == *curve_id)
                    && let SketchCurve::Line { start_idx, end_idx, .. } = *cv
                    && start_idx < points.len() && end_idx < points.len()
                {
                    let mid = 0.5 * (points[start_idx] + points[end_idx]);
                    let dx = points[*pt_idx].x - mid.x;
                    let dy = points[*pt_idx].y - mid.y;
                    let err = (dx * dx + dy * dy).sqrt();
                    max_geo_res = max_geo_res.max(err);
                    r_vec.push(w_geo * 2.0 * dx);
                    r_vec.push(w_geo * 2.0 * dy);
                }
            }
            SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
                let pt_idx = *pt_idx;
                if pt_idx < points.len() {
                    match curves.iter().find(|c| c.id() == *curve_id) {
                        Some(SketchCurve::Line { start_idx, end_idx, .. }) => {
                            let (s, e) = (*start_idx, *end_idx);
                            if s < points.len() && e < points.len() {
                                let v = points[e] - points[s];
                                let len = v.length();
                                if len > 1e-9 {
                                    let t = v / len;
                                    let n = DVec2::new(-t.y, t.x);
                                    let res = (points[pt_idx] - points[s]).dot(n);
                                    max_geo_res = max_geo_res.max(res.abs());
                                    r_vec.push(w_geo * res);
                                }
                            }
                        }
                        Some(SketchCurve::Circle { center_idx, radius_mm, .. }) => {
                            let (c, r) = (*center_idx, *radius_mm);
                            if c < points.len() {
                                let dist = (points[pt_idx] - points[c]).length();
                                let res = dist - r;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                        }
                        Some(SketchCurve::Arc { center_idx, start_idx, end_idx, .. }) => {
                            let (c, s, e) = (*center_idx, *start_idx, *end_idx);
                            if c < points.len() && s < points.len() && e < points.len() {
                                let dist = (points[pt_idx] - points[c]).length();
                                let r = 0.5 * ((points[s] - points[c]).length() + (points[e] - points[c]).length());
                                let res = dist - r;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                        }
                        Some(c @ SketchCurve::Spline { .. }) => {
                            if let Some(b) = c.bezier(points) {
                                // Signed, so that it changes smoothly through zero.
                                let (t, d) = bezier_closest(&b, points[pt_idx]);
                                let along = bezier_at(&b, (t + 1e-4).min(1.0)) - bezier_at(&b, (t - 1e-4).max(0.0));
                                let res = d * along.perp_dot(points[pt_idx] - bezier_at(&b, t)).signum();
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                        }
                        None => {}
                    }
                }
            }
            SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
                let (p0, p1) = (*p0, *p1);
                if p0 < points.len() && p1 < points.len()
                    && let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|c| c.id() == *axis_curve_id)
                {
                    let (sa, ea) = (*start_idx, *end_idx);
                    if sa < points.len() && ea < points.len() {
                        let a0 = points[sa];
                        let v = points[ea] - a0;
                        if v.length_squared() > 1e-18 {
                            let t = v.normalize();
                            let n = DVec2::new(-t.y, t.x);
                            let r0 = points[p0] - 2.0 * (points[p0] - a0).dot(n) * n;
                            let rx = points[p1].x - r0.x;
                            let ry = points[p1].y - r0.y;
                            let err = (rx * rx + ry * ry).sqrt();
                            max_geo_res = max_geo_res.max(err);
                            r_vec.push(w_geo * rx);
                            r_vec.push(w_geo * ry);
                        }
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
                        let la = (points[ea] - points[sa]).length();
                        let lb = (points[eb] - points[sb]).length();
                        let res = la - lb;
                        max_geo_res = max_geo_res.max(res.abs());
                        r_vec.push(w_geo * res);
                    } else if let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points)) {
                        let res = ra - rb;
                        max_geo_res = max_geo_res.max(res.abs());
                        r_vec.push(w_geo * res);
                    }
                }
            }
            SketchConstraint::Tangent { curve_a, curve_b } => {
                let ca = curves.iter().find(|c| c.id() == *curve_a);
                let cb = curves.iter().find(|c| c.id() == *curve_b);
                if let (Some(ca), Some(cb)) = (ca, cb) {
                    if let Some(res) = spline_tangency(points, ca, cb, constraints) {
                        max_geo_res = max_geo_res.max(res.abs());
                        r_vec.push(w_geo * res);
                        tan_idx += 1;
                        continue;
                    }
                    let (line, circ) = match (ca, cb) {
                        (SketchCurve::Line { .. }, _) => (ca, cb),
                        (_, SketchCurve::Line { .. }) => (cb, ca),
                        _ => {
                            // Two circles / arcs
                            if let (
                                SketchCurve::Arc { center_idx: ca_idx, start_idx: sa, end_idx: ea, .. },
                                SketchCurve::Arc { center_idx: cb_idx, start_idx: sb, end_idx: eb, .. },
                            ) = (*ca, *cb) && ca_idx < points.len() && cb_idx < points.len()
                            {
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
                                    let rad_a = points[p_tan] - points[ca_idx];
                                    let rad_b = points[p_tan] - points[cb_idx];
                                    let la = rad_a.length();
                                    let lb = rad_b.length();
                                    if la > 1e-9 && lb > 1e-9 {
                                        let ua = rad_a / la;
                                        let ub = rad_b / lb;
                                        let res = ua.perp_dot(ub) * 10.0;
                                        max_geo_res = max_geo_res.max(res.abs());
                                        r_vec.push(w_geo * res);
                                        tan_idx += 1;
                                        continue;
                                    }
                                }
                            }
                            if let (Some(ia), Some(ib)) = (ca.center_idx(), cb.center_idx())
                                && let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points))
                                && ia < points.len() && ib < points.len()
                            {
                                let dist = (points[ib] - points[ia]).length();
                                let is_ext = ctx.tangent_circ_circ_ext.get(tan_idx).copied().unwrap_or(true);
                                let target_r = if is_ext { ra + rb } else { (ra - rb).abs() };
                                let res = dist - target_r;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                            tan_idx += 1;
                            continue;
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
                                    let res = u_line.dot(u_rad) * 10.0;
                                    max_geo_res = max_geo_res.max(res.abs());
                                    r_vec.push(w_geo * res);
                                    tan_idx += 1;
                                    continue;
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
                                let sign = ctx.tangent_line_circ_signs.get(tan_idx).copied().unwrap_or(1.0);
                                let res = (points[c_idx] - points[s]).dot(n) - sign * r;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                        }
                    }
                    tan_idx += 1;
                }
            }
            SketchConstraint::Dimension { kind, value_mm, label_pos_uv, driven, .. } => {
                if *driven {
                    dim_idx += 1;
                    continue;
                }
                let sgn = ctx.dim_signs.get(dim_idx).copied().unwrap_or(1.0);
                match kind {
                    DimensionKind::Horizontal { p0, p1 } => {
                        let (p0, p1) = (*p0, *p1);
                        if p0 < points.len() && p1 < points.len() {
                            let res = (points[p1].x - points[p0].x) - sgn * value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::Vertical { p0, p1 } => {
                        let (p0, p1) = (*p0, *p1);
                        if p0 < points.len() && p1 < points.len() {
                            let res = (points[p1].y - points[p0].y) - sgn * value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::Direct { p0, p1 } => {
                        let (p0, p1) = (*p0, *p1);
                        if p0 < points.len() && p1 < points.len() {
                            let dist = (points[p1] - points[p0]).length();
                            let res = dist - value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::Diameter { curve_id } => {
                        if let Some(c) = curves.iter().find(|cv| cv.id() == *curve_id)
                            && let Some(r) = c.radius(points)
                        {
                            let res = 2.0 * r - value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::Radius { curve_id } => {
                        if let Some(c) = curves.iter().find(|cv| cv.id() == *curve_id)
                            && let Some(r) = c.radius(points)
                        {
                            let res = r - value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::LineLineDistance { line_a, line_b } => {
                        let ca = curves.iter().find(|cv| cv.id() == *line_a);
                        let cb = curves.iter().find(|cv| cv.id() == *line_b);
                        if let (
                            Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                            Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                        ) = (ca.copied(), cb.copied()) && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len()
                        {
                            let va = points[ea] - points[sa];
                            let vb = points[eb] - points[sb];
                            let lena = va.length();
                            let lenb = vb.length();
                            if lena > 1e-9 && lenb > 1e-9 {
                                let ta = va / lena;
                                let tb = vb / lenb;
                                let na = DVec2::new(-ta.y, ta.x);
                                let mid_b = 0.5 * (points[sb] + points[eb]);
                                let parallel_res = ta.perp_dot(tb) * 25.0;
                                let dist_res = (mid_b - points[sa]).dot(na) - sgn * value_mm;
                                max_geo_res = max_geo_res.max(dist_res.abs()).max(parallel_res.abs() / 25.0);
                                r_vec.push(w_geo * parallel_res);
                                r_vec.push(w_geo * dist_res);
                            }
                        }
                    }
                    DimensionKind::LinePointDistance { line_id, pt_idx } => {
                        let pt_idx = *pt_idx;
                        if let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|cv| cv.id() == *line_id) {
                            let (s, e) = (*start_idx, *end_idx);
                            if s < points.len() && e < points.len() && pt_idx < points.len() {
                                let v = points[e] - points[s];
                                let len = v.length();
                                if len > 1e-9 {
                                    let t = v / len;
                                    let n = DVec2::new(-t.y, t.x);
                                    let res = (points[pt_idx] - points[s]).dot(n) - sgn * value_mm;
                                    max_geo_res = max_geo_res.max(res.abs());
                                    r_vec.push(w_geo * res);
                                }
                            }
                        }
                    }
                    DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                        let ca = curves.iter().find(|cv| cv.id() == *circle_a);
                        let cb = curves.iter().find(|cv| cv.id() == *circle_b);
                        if let (Some(ca), Some(cb)) = (ca, cb)
                            && let (Some(ia), Some(ib)) = (ca.center_idx(), cb.center_idx())
                            && let (Some(ra), Some(rb)) = (ca.radius(points), cb.radius(points))
                            && ia < points.len() && ib < points.len()
                        {
                            let d_center = (points[ib] - points[ia]).length();
                            let is_concentric = d_center < 1e-4
                                || ia == ib
                                || constraints.iter().any(|c| match c {
                                    SketchConstraint::Concentric { curve_a: a, curve_b: b } => {
                                        (*a == *circle_a && *b == *circle_b) || (*a == *circle_b && *b == *circle_a)
                                    }
                                    _ => false,
                                });
                            if is_concentric {
                                let cur = (ra - rb).abs();
                                let res = cur - value_mm;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            } else if let Some(cur) = measure_dimension(*kind, points, curves) {
                                let res = cur - value_mm;
                                max_geo_res = max_geo_res.max(res.abs());
                                r_vec.push(w_geo * res);
                            }
                        }
                    }
                    DimensionKind::CircleLineDistance { .. }
                    | DimensionKind::CirclePointDistance { .. } => {
                        if let Some(cur) = measure_dimension(*kind, points, curves) {
                            let res = cur - value_mm;
                            max_geo_res = max_geo_res.max(res.abs());
                            r_vec.push(w_geo * res);
                        }
                    }
                    DimensionKind::Angle { line_a, line_b } => {
                        if let Some(cur_deg) = measure_angle_between_lines_at(points, curves, *line_a, *line_b, Some(*label_pos_uv)) {
                            let err_deg = (cur_deg - value_mm).abs();
                            max_geo_res = max_geo_res.max(err_deg);
                            let res_rad = (cur_deg - value_mm).to_radians() * 25.0;
                            r_vec.push(w_geo * res_rad);
                        }
                    }
                }
                dim_idx += 1;
            }
        }
    }

    // Retention spring for circles without driving radius dimension/equal (soft term only)
    for curve in curves.iter().filter(|_| soft) {
        if let SketchCurve::Circle { id, radius_mm, .. } = *curve
            && !has_radius_driving_constraint(id, constraints)
            && let Some(&(_, init_r)) = ctx.init_circle_radii.iter().find(|(cid, _)| *cid == id)
        {
            r_vec.push(w_geo * 0.5 * (radius_mm - init_r));
        }
    }

    // Soft Drag Springs
    let w_drag = 0.35;
    for &(idx, target) in dragged_pts {
        if idx < points.len() && !is_point_fixed(idx, curves, constraints) {
            r_vec.push(w_drag * (points[idx].x - target.x));
            r_vec.push(w_drag * (points[idx].y - target.y));
        }
    }

    (r_vec, max_geo_res)
}

fn constraints_conflict(c1: &SketchConstraint, c2: &SketchConstraint) -> bool {
    match (c1, c2) {
        (
            SketchConstraint::Dimension { kind: k1, driven: false, .. },
            SketchConstraint::Dimension { kind: k2, driven: false, .. },
        ) => are_dimension_kinds_equivalent(*k1, *k2),
        (SketchConstraint::FixPoint { pt_idx: p1, .. }, SketchConstraint::FixPoint { pt_idx: p2, .. }) => p1 == p2,
        (SketchConstraint::FixCurve { curve_id: c1 }, SketchConstraint::FixCurve { curve_id: c2 }) => c1 == c2,
        (SketchConstraint::Horizontal { p0: a0, p1: a1 }, SketchConstraint::Horizontal { p0: b0, p1: b1 })
        | (SketchConstraint::Vertical { p0: a0, p1: a1 }, SketchConstraint::Vertical { p0: b0, p1: b1 }) => {
            (a0 == b0 && a1 == b1) || (a0 == b1 && a1 == b0)
        }
        (SketchConstraint::Horizontal { p0: a0, p1: a1 }, SketchConstraint::Vertical { p0: b0, p1: b1 })
        | (SketchConstraint::Vertical { p0: a0, p1: a1 }, SketchConstraint::Horizontal { p0: b0, p1: b1 }) => {
            (a0 == b0 && a1 == b1) || (a0 == b1 && a1 == b0)
        }
        (SketchConstraint::Coincident { p0: a0, p1: a1 }, SketchConstraint::Coincident { p0: b0, p1: b1 }) => {
            (a0 == b0 && a1 == b1) || (a0 == b1 && a1 == b0)
        }
        (SketchConstraint::Concentric { curve_a: a0, curve_b: a1 }, SketchConstraint::Concentric { curve_a: b0, curve_b: b1 })
        | (SketchConstraint::Parallel { curve_a: a0, curve_b: a1 }, SketchConstraint::Parallel { curve_a: b0, curve_b: b1 })
        | (SketchConstraint::Equal { curve_a: a0, curve_b: a1 }, SketchConstraint::Equal { curve_a: b0, curve_b: b1 }) => {
            (a0 == b0 && a1 == b1) || (a0 == b1 && a1 == b0)
        }
        _ => false,
    }
}

fn mark_constraint_entities_overconstrained(
    c: &SketchConstraint,
    pt_status: &mut [EntityConstraintStatus],
    cv_status: &mut [EntityConstraintStatus],
    curves: &[SketchCurve],
) {
    match c {
        SketchConstraint::FixPoint { pt_idx, .. } => {
            if *pt_idx < pt_status.len() { pt_status[*pt_idx] = EntityConstraintStatus::OverConstrained; }
        }
        SketchConstraint::FixCurve { curve_id } => {
            if let Some(idx) = curves.iter().position(|cv| cv.id() == *curve_id) {
                cv_status[idx] = EntityConstraintStatus::OverConstrained;
            }
        }
        SketchConstraint::Coincident { p0, p1 }
        | SketchConstraint::Horizontal { p0, p1 }
        | SketchConstraint::Vertical { p0, p1 } => {
            if *p0 < pt_status.len() { pt_status[*p0] = EntityConstraintStatus::OverConstrained; }
            if *p1 < pt_status.len() { pt_status[*p1] = EntityConstraintStatus::OverConstrained; }
        }
        SketchConstraint::Parallel { curve_a, curve_b }
        | SketchConstraint::Concentric { curve_a, curve_b }
        | SketchConstraint::Tangent { curve_a, curve_b }
        | SketchConstraint::Equal { curve_a, curve_b } => {
            if let Some(i) = curves.iter().position(|cv| cv.id() == *curve_a) {
                cv_status[i] = EntityConstraintStatus::OverConstrained;
            }
            if let Some(i) = curves.iter().position(|cv| cv.id() == *curve_b) {
                cv_status[i] = EntityConstraintStatus::OverConstrained;
            }
        }
        SketchConstraint::PointOnCurve { pt_idx, curve_id }
        | SketchConstraint::Midpoint { pt_idx, curve_id } => {
            if *pt_idx < pt_status.len() { pt_status[*pt_idx] = EntityConstraintStatus::OverConstrained; }
            if let Some(i) = curves.iter().position(|cv| cv.id() == *curve_id) {
                cv_status[i] = EntityConstraintStatus::OverConstrained;
            }
        }
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
            if *p0 < pt_status.len() { pt_status[*p0] = EntityConstraintStatus::OverConstrained; }
            if *p1 < pt_status.len() { pt_status[*p1] = EntityConstraintStatus::OverConstrained; }
            if let Some(i) = curves.iter().position(|cv| cv.id() == *axis_curve_id) {
                cv_status[i] = EntityConstraintStatus::OverConstrained;
            }
        }
        SketchConstraint::Dimension { kind, .. } => {
            match kind {
                DimensionKind::Horizontal { p0, p1 }
                | DimensionKind::Vertical { p0, p1 }
                | DimensionKind::Direct { p0, p1 } => {
                    if *p0 < pt_status.len() { pt_status[*p0] = EntityConstraintStatus::OverConstrained; }
                    if *p1 < pt_status.len() { pt_status[*p1] = EntityConstraintStatus::OverConstrained; }
                }
                DimensionKind::Radius { curve_id } | DimensionKind::Diameter { curve_id } => {
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *curve_id) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
                DimensionKind::LineLineDistance { line_a, line_b }
                | DimensionKind::Angle { line_a, line_b } => {
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *line_a) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *line_b) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
                DimensionKind::LinePointDistance { line_id, pt_idx } => {
                    if *pt_idx < pt_status.len() { pt_status[*pt_idx] = EntityConstraintStatus::OverConstrained; }
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *line_id) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
                DimensionKind::CircleLineDistance { circle_id, line_id, .. } => {
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *circle_id) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *line_id) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
                DimensionKind::CirclePointDistance { circle_id, pt_idx, .. } => {
                    if *pt_idx < pt_status.len() { pt_status[*pt_idx] = EntityConstraintStatus::OverConstrained; }
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *circle_id) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
                DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *circle_a) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                    if let Some(i) = curves.iter().position(|cv| cv.id() == *circle_b) {
                        cv_status[i] = EntityConstraintStatus::OverConstrained;
                    }
                }
            }
        }
    }
}

pub fn classify_sketch_status(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraints: &[SketchConstraint],
) -> (Vec<EntityConstraintStatus>, Vec<EntityConstraintStatus>) {
    let mut pt_status = vec![EntityConstraintStatus::UnderConstrained; points.len()];
    let mut cv_status = vec![EntityConstraintStatus::UnderConstrained; curves.len()];

    // 1. Check for conflicting driving constraints on the same entity
    for i in 0..constraints.len() {
        let c1 = &constraints[i];
        if matches!(c1, SketchConstraint::Dimension { driven: true, .. }) {
            continue;
        }
        for c2 in &constraints[i + 1..] {
            if matches!(c2, SketchConstraint::Dimension { driven: true, .. }) {
                continue;
            }
            if constraints_conflict(c1, c2) {
                mark_constraint_entities_overconstrained(c1, &mut pt_status, &mut cv_status, curves);
                mark_constraint_entities_overconstrained(c2, &mut pt_status, &mut cv_status, curves);
            }
        }
    }

    // Flag constraints whose single-constraint residual after solving exceeds 0.25 (or 0.05 rad for angles)
    for c in constraints {
        if let SketchConstraint::Dimension { driven: true, .. } = c {
            continue;
        }
        let single_res = compute_single_constraint_residual(points, curves, c);
        let thresh = match c {
            SketchConstraint::Dimension { kind: DimensionKind::Angle { .. }, .. } => 0.05_f64.to_degrees(),
            _ => 0.25,
        };
        if single_res > thresh {
            mark_constraint_entities_overconstrained(c, &mut pt_status, &mut cv_status, curves);
        }
    }

    // If an Equal constraint is well-satisfied (residual < 1e-3), ensure its entities are not falsely marked OverConstrained
    for c in constraints {
        if let SketchConstraint::Equal { curve_a, curve_b } = c {
            let single_res = compute_single_constraint_residual(points, curves, c);
            if single_res < 1e-3 {
                if let Some(ia) = curves.iter().position(|cv| cv.id() == *curve_a) {
                    if cv_status[ia] == EntityConstraintStatus::OverConstrained {
                        cv_status[ia] = EntityConstraintStatus::UnderConstrained;
                    }
                    match curves[ia] {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            if start_idx < pt_status.len() && pt_status[start_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[start_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if end_idx < pt_status.len() && pt_status[end_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[end_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                        SketchCurve::Spline { .. } => {
                            for i in curves[ia].points_used().filter(|i| *i < points.len()) {
                                if pt_status[i] == EntityConstraintStatus::OverConstrained {
                                    pt_status[i] = EntityConstraintStatus::UnderConstrained;
                                }
                            }
                        }
                        SketchCurve::Circle { center_idx, .. } => {
                            if center_idx < pt_status.len() && pt_status[center_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[center_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                        SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                            if center_idx < pt_status.len() && pt_status[center_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[center_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if start_idx < pt_status.len() && pt_status[start_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[start_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if end_idx < pt_status.len() && pt_status[end_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[end_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                    }
                }
                if let Some(ib) = curves.iter().position(|cv| cv.id() == *curve_b) {
                    if cv_status[ib] == EntityConstraintStatus::OverConstrained {
                        cv_status[ib] = EntityConstraintStatus::UnderConstrained;
                    }
                    match curves[ib] {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            if start_idx < pt_status.len() && pt_status[start_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[start_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if end_idx < pt_status.len() && pt_status[end_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[end_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                        SketchCurve::Spline { .. } => {
                            for i in curves[ib].points_used().filter(|i| *i < points.len()) {
                                if pt_status[i] == EntityConstraintStatus::OverConstrained {
                                    pt_status[i] = EntityConstraintStatus::UnderConstrained;
                                }
                            }
                        }
                        SketchCurve::Circle { center_idx, .. } => {
                            if center_idx < pt_status.len() && pt_status[center_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[center_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                        SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                            if center_idx < pt_status.len() && pt_status[center_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[center_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if start_idx < pt_status.len() && pt_status[start_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[start_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                            if end_idx < pt_status.len() && pt_status[end_idx] == EntityConstraintStatus::OverConstrained {
                                pt_status[end_idx] = EntityConstraintStatus::UnderConstrained;
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Propagate coordinate locks
    let mut x_locked = vec![false; points.len()];
    let mut y_locked = vec![false; points.len()];
    let mut r_locked = vec![false; curves.len()];

    for (i, _) in points.iter().enumerate() {
        if is_point_fixed(i, curves, constraints) {
            x_locked[i] = true;
            y_locked[i] = true;
        }
    }
    for (ci, c) in curves.iter().enumerate() {
        if is_curve_fixed(c.id(), constraints) {
            r_locked[ci] = true;
            if let Some(cnt) = c.center_idx() && cnt < points.len() {
                x_locked[cnt] = true;
                y_locked[cnt] = true;
            }
            for i in c.points_used().filter(|i| *i < points.len()) {
                x_locked[i] = true;
                y_locked[i] = true;
            }
        }
    }

    for _ in 0..20 {
        let mut changed = false;
        for c in constraints {
            match c {
                SketchConstraint::Coincident { p0, p1 } => {
                    let (p0, p1) = (*p0, *p1);
                    if p0 < points.len() && p1 < points.len() {
                        if x_locked[p0] != x_locked[p1] {
                            let lock = x_locked[p0] || x_locked[p1];
                            x_locked[p0] = lock; x_locked[p1] = lock;
                            changed = true;
                        }
                        if y_locked[p0] != y_locked[p1] {
                            let lock = y_locked[p0] || y_locked[p1];
                            y_locked[p0] = lock; y_locked[p1] = lock;
                            changed = true;
                        }
                    }
                }
                SketchConstraint::Horizontal { p0, p1 } => {
                    let (p0, p1) = (*p0, *p1);
                    if p0 < points.len() && p1 < points.len() && y_locked[p0] != y_locked[p1] {
                        let lock = y_locked[p0] || y_locked[p1];
                        y_locked[p0] = lock; y_locked[p1] = lock;
                        changed = true;
                    }
                }
                SketchConstraint::Vertical { p0, p1 } => {
                    let (p0, p1) = (*p0, *p1);
                    if p0 < points.len() && p1 < points.len() && x_locked[p0] != x_locked[p1] {
                        let lock = x_locked[p0] || x_locked[p1];
                        x_locked[p0] = lock; x_locked[p1] = lock;
                        changed = true;
                    }
                }
                SketchConstraint::Midpoint { pt_idx, curve_id } => {
                    let pt = *pt_idx;
                    if pt < points.len()
                        && let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|cv| cv.id() == *curve_id)
                        && *start_idx < points.len() && *end_idx < points.len()
                    {
                        let (s, e) = (*start_idx, *end_idx);
                        if x_locked[s] && x_locked[e] && !x_locked[pt] { x_locked[pt] = true; changed = true; }
                        if y_locked[s] && y_locked[e] && !y_locked[pt] { y_locked[pt] = true; changed = true; }
                        if x_locked[pt] && x_locked[s] && !x_locked[e] { x_locked[e] = true; changed = true; }
                        if y_locked[pt] && y_locked[s] && !y_locked[e] { y_locked[e] = true; changed = true; }
                        if x_locked[pt] && x_locked[e] && !x_locked[s] { x_locked[s] = true; changed = true; }
                        if y_locked[pt] && y_locked[e] && !y_locked[s] { y_locked[s] = true; changed = true; }
                    }
                }
                SketchConstraint::Concentric { curve_a, curve_b } => {
                    let ca = curves.iter().find(|cv| cv.id() == *curve_a).and_then(|cv| cv.center_idx());
                    let cb = curves.iter().find(|cv| cv.id() == *curve_b).and_then(|cv| cv.center_idx());
                    if let (Some(a), Some(b)) = (ca, cb) && a < points.len() && b < points.len() {
                        if x_locked[a] != x_locked[b] {
                            let l = x_locked[a] || x_locked[b];
                            x_locked[a] = l; x_locked[b] = l; changed = true;
                        }
                        if y_locked[a] != y_locked[b] {
                            let l = y_locked[a] || y_locked[b];
                            y_locked[a] = l; y_locked[b] = l; changed = true;
                        }
                    }
                }
                SketchConstraint::Dimension { kind, driven: false, .. } => {
                    match kind {
                        DimensionKind::Horizontal { p0, p1 } => {
                            let (p0, p1) = (*p0, *p1);
                            if p0 < points.len() && p1 < points.len() && x_locked[p0] != x_locked[p1] {
                                let l = x_locked[p0] || x_locked[p1];
                                x_locked[p0] = l; x_locked[p1] = l; changed = true;
                            }
                        }
                        DimensionKind::Vertical { p0, p1 } => {
                            let (p0, p1) = (*p0, *p1);
                            if p0 < points.len() && p1 < points.len() && y_locked[p0] != y_locked[p1] {
                                let l = y_locked[p0] || y_locked[p1];
                                y_locked[p0] = l; y_locked[p1] = l; changed = true;
                            }
                        }
                        DimensionKind::Direct { p0, p1 } => {
                            let (p0, p1) = (*p0, *p1);
                            if p0 < points.len() && p1 < points.len() {
                                if x_locked[p0] && y_locked[p0] && x_locked[p1] && !y_locked[p1] {
                                    y_locked[p1] = true; changed = true;
                                } else if x_locked[p0] && y_locked[p0] && !x_locked[p1] && y_locked[p1] {
                                    x_locked[p1] = true; changed = true;
                                }
                            }
                        }
                        DimensionKind::Radius { curve_id } | DimensionKind::Diameter { curve_id } => {
                            if let Some(i) = curves.iter().position(|cv| cv.id() == *curve_id)
                                && !r_locked[i]
                            {
                                r_locked[i] = true; changed = true;
                            }
                        }
                        DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                            let ia = curves.iter().position(|cv| cv.id() == *circle_a);
                            let ib = curves.iter().position(|cv| cv.id() == *circle_b);
                            if let (Some(ia), Some(ib)) = (ia, ib) {
                                let ca = &curves[ia];
                                let cb = &curves[ib];
                                if let (Some(cnt_a), Some(cnt_b)) = (ca.center_idx(), cb.center_idx())
                                    && cnt_a < points.len() && cnt_b < points.len()
                                {
                                    let is_concentric = cnt_a == cnt_b
                                        || are_pts_coincident(cnt_a, cnt_b, constraints)
                                        || constraints.iter().any(|c| match c {
                                            SketchConstraint::Concentric { curve_a, curve_b } => {
                                                (*curve_a == *circle_a && *curve_b == *circle_b)
                                                    || (*curve_a == *circle_b && *curve_b == *circle_a)
                                            }
                                            _ => false,
                                        })
                                        || (points[cnt_a] - points[cnt_b]).length() < 1e-4;

                                    if is_concentric {
                                        if x_locked[cnt_a] && y_locked[cnt_a] && r_locked[ia] {
                                            if !r_locked[ib] { r_locked[ib] = true; changed = true; }
                                            if !x_locked[cnt_b] { x_locked[cnt_b] = true; changed = true; }
                                            if !y_locked[cnt_b] { y_locked[cnt_b] = true; changed = true; }
                                        }
                                        if x_locked[cnt_b] && y_locked[cnt_b] && r_locked[ib] {
                                            if !r_locked[ia] { r_locked[ia] = true; changed = true; }
                                            if !x_locked[cnt_a] { x_locked[cnt_a] = true; changed = true; }
                                            if !y_locked[cnt_a] { y_locked[cnt_a] = true; changed = true; }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                SketchConstraint::Equal { curve_a, curve_b } => {
                    let ia = curves.iter().position(|cv| cv.id() == *curve_a);
                    let ib = curves.iter().position(|cv| cv.id() == *curve_b);
                    if let (Some(ia), Some(ib)) = (ia, ib) {
                        if r_locked[ia] != r_locked[ib] {
                            let l = r_locked[ia] || r_locked[ib];
                            r_locked[ia] = l;
                            r_locked[ib] = l;
                            changed = true;
                        }
                        let ca = &curves[ia];
                        let cb = &curves[ib];
                        if let (
                            SketchCurve::Line { start_idx: sa, end_idx: ea, .. },
                            SketchCurve::Line { start_idx: sb, end_idx: eb, .. },
                        ) = (*ca, *cb)
                            && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len()
                        {
                            let a_fixed_len = (x_locked[sa] && y_locked[sa] && x_locked[ea] && y_locked[ea])
                                || constraints.iter().any(|c| match c {
                                    SketchConstraint::Dimension { kind: DimensionKind::Direct { p0, p1 }, driven: false, .. } => {
                                        (*p0 == sa && *p1 == ea) || (*p0 == ea && *p1 == sa)
                                    }
                                    _ => false,
                                });
                            let b_fixed_len = (x_locked[sb] && y_locked[sb] && x_locked[eb] && y_locked[eb])
                                || constraints.iter().any(|c| match c {
                                    SketchConstraint::Dimension { kind: DimensionKind::Direct { p0, p1 }, driven: false, .. } => {
                                        (*p0 == sb && *p1 == eb) || (*p0 == eb && *p1 == sb)
                                    }
                                    _ => false,
                                });

                            if a_fixed_len && !b_fixed_len {
                                if x_locked[sb] && y_locked[sb] {
                                    if y_locked[eb] && !x_locked[eb] { x_locked[eb] = true; changed = true; }
                                    if x_locked[eb] && !y_locked[eb] { y_locked[eb] = true; changed = true; }
                                }
                                if x_locked[eb] && y_locked[eb] {
                                    if y_locked[sb] && !x_locked[sb] { x_locked[sb] = true; changed = true; }
                                    if x_locked[sb] && !y_locked[sb] { y_locked[sb] = true; changed = true; }
                                }
                            }
                            if b_fixed_len && !a_fixed_len {
                                if x_locked[sa] && y_locked[sa] {
                                    if y_locked[ea] && !x_locked[ea] { x_locked[ea] = true; changed = true; }
                                    if x_locked[ea] && !y_locked[ea] { y_locked[ea] = true; changed = true; }
                                }
                                if x_locked[ea] && y_locked[ea] {
                                    if y_locked[sa] && !x_locked[sa] { x_locked[sa] = true; changed = true; }
                                    if x_locked[sa] && !y_locked[sa] { y_locked[sa] = true; changed = true; }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }

    // Rank-based degrees-of-freedom analysis (exact for any constraint combination, e.g. regular
    // polygons built from point-on-circle + equal constraints). The propagation heuristics above
    // remain the fallback for sketches too large to analyse interactively.
    if let Some(report) = analyze_sketch_dof(points, curves, constraints) {
        x_locked.copy_from_slice(&report.point_determined);
        y_locked.copy_from_slice(&report.point_determined);
        for (ci, locked) in r_locked.iter_mut().enumerate() {
            *locked = report.radius_determined[ci];
        }
    }

    // Classify points
    for i in 0..points.len() {
        if pt_status[i] == EntityConstraintStatus::OverConstrained {
            continue;
        }
        if x_locked[i] && y_locked[i] {
            pt_status[i] = EntityConstraintStatus::FullyConstrained;
        } else {
            pt_status[i] = EntityConstraintStatus::UnderConstrained;
        }
    }

    // Classify curves
    for (ci, curve) in curves.iter().enumerate() {
        if cv_status[ci] == EntityConstraintStatus::OverConstrained {
            continue;
        }
        let is_fully = match *curve {
            SketchCurve::Line { start_idx, end_idx, .. } => {
                start_idx < points.len() && end_idx < points.len()
                    && pt_status[start_idx] == EntityConstraintStatus::FullyConstrained
                    && pt_status[end_idx] == EntityConstraintStatus::FullyConstrained
            }
            SketchCurve::Spline { .. } => curve.points_used().all(|i| i < points.len() && pt_status[i] == EntityConstraintStatus::FullyConstrained),
            SketchCurve::Circle { center_idx, .. } => {
                center_idx < points.len()
                    && pt_status[center_idx] == EntityConstraintStatus::FullyConstrained
                    && r_locked[ci]
            }
            SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                center_idx < points.len() && start_idx < points.len() && end_idx < points.len()
                    && pt_status[center_idx] == EntityConstraintStatus::FullyConstrained
                    && pt_status[start_idx] == EntityConstraintStatus::FullyConstrained
                    && pt_status[end_idx] == EntityConstraintStatus::FullyConstrained
            }
        };
        cv_status[ci] = if is_fully {
            EntityConstraintStatus::FullyConstrained
        } else {
            EntityConstraintStatus::UnderConstrained
        };
    }

    (pt_status, cv_status)
}

/// Constraint set that keeps an n-gon regular: every vertex on the construction circumcircle and
/// every side equal to the first one. With the circumcircle this leaves exactly 4 DOF (center x/y,
/// size, rotation) and contains no redundant equations, so one size dimension (a side, or the
/// circle diameter) plus position and orientation fully defines the polygon.
///
/// `incircle_id` (circumscribed polygons) is an optional second construction circle that must
/// share the circumcircle's center point; it is made tangent to the first side only (one equation
/// for its one radius DOF), so dimensioning it ("across flats") also drives the polygon without
/// over-constraining it. Tangency to *every* side plus equal sides is NOT sufficient for a regular
/// polygon (a rhombus satisfies it), which is why vertices-on-circumcircle is always used.
pub fn regular_polygon_constraints(
    side_ids: &[u32],
    vertex_indices: &[usize],
    circumcircle_id: u32,
    incircle_id: Option<u32>,
) -> Vec<SketchConstraint> {
    let mut out = Vec::with_capacity(side_ids.len() * 2 + 1);
    for &v in vertex_indices {
        out.push(SketchConstraint::PointOnCurve { pt_idx: v, curve_id: circumcircle_id });
    }
    if let Some((&first, rest)) = side_ids.split_first() {
        for &s in rest {
            out.push(SketchConstraint::Equal { curve_a: first, curve_b: s });
        }
        if let Some(inc) = incircle_id {
            out.push(SketchConstraint::Tangent { curve_a: first, curve_b: inc });
        }
    }
    out
}

/// Result of the rank-based degrees-of-freedom analysis of a sketch.
#[derive(Clone, Debug, PartialEq)]
pub struct SketchDofReport {
    /// Number of free solver variables (2 per non-fixed point + 1 per non-fixed circle radius).
    pub free_variables: usize,
    /// Rank of the constraint Jacobian.
    pub rank: usize,
    /// Non-trivial constraint equations that are linearly dependent on others (redundant).
    pub redundant_equations: usize,
    /// `true` when the point position is uniquely determined by the constraints (locally).
    pub point_determined: Vec<bool>,
    /// Per curve index: `true` when the circle radius is determined (non-circles: always `true`).
    pub radius_determined: Vec<bool>,
}

impl SketchDofReport {
    /// Remaining degrees of freedom.
    pub fn remaining_dofs(&self) -> usize {
        self.free_variables - self.rank
    }
}

/// Above this many free variables the interactive DOF analysis is skipped (render-thread budget).
const DOF_ANALYSIS_MAX_VARS: usize = 240;

/// Rank-based DOF analysis: builds the Jacobian of the hard constraint equations at the current
/// state, reduces it to row-echelon form and reports which variables are pinned (a variable is
/// determined iff it has no component in the Jacobian null space). Returns `None` for sketches
/// too large to analyse interactively.
pub fn analyze_sketch_dof(
    points: &[DVec2],
    curves: &[SketchCurve],
    constraints: &[SketchConstraint],
) -> Option<SketchDofReport> {
    let (point_dof, circle_dof, n) = build_dof_layout(points, curves, constraints);
    if n > DOF_ANALYSIS_MAX_VARS || !points.iter().all(|p| p.is_finite()) {
        return None;
    }
    let mut pts = points.to_vec();
    let mut cvs = curves.to_vec();
    let ctx = SolverContext::new(&pts, &cvs, constraints);
    let (r0, _) = eval_residual_vec(&pts, &cvs, constraints, &[], &ctx, false);
    let m = r0.len();
    if m > 4 * DOF_ANALYSIS_MAX_VARS {
        return None;
    }
    let mut x = pack_x(&pts, &cvs, &point_dof, &circle_dof, n);
    let lm = LmLayout { point_dof: &point_dof, circle_dof: &circle_dof, n_dofs: n };
    let cols = residual_jacobian(&mut x, &lm, &mut pts, &mut cvs, constraints, &[], &ctx, false, m);

    // Row-major copy, dropping all-zero rows (equations on fully fixed geometry).
    let mut rows: Vec<Vec<f64>> = (0..m)
        .map(|i| (0..n).map(|j| cols[j][i]).collect::<Vec<f64>>())
        .filter(|r: &Vec<f64>| r.iter().any(|v| v.abs() > 1e-9))
        .collect();
    let nonzero_rows = rows.len();
    for r in &mut rows {
        let s = r.iter().fold(0.0f64, |a, v| a.max(v.abs()));
        if s > 0.0 {
            for v in r.iter_mut() {
                *v /= s;
            }
        }
    }

    // Gauss-Jordan elimination with partial pivoting.
    let tol = 1e-6;
    let mut pivot_row_of_col: Vec<Option<usize>> = vec![None; n];
    let mut rank = 0;
    for col in 0..n {
        if rank >= rows.len() {
            break;
        }
        let (best, best_val) = (rank..rows.len())
            .map(|r| (r, rows[r][col].abs()))
            .fold((rank, 0.0), |acc, cur| if cur.1 > acc.1 { cur } else { acc });
        if best_val <= tol {
            continue;
        }
        rows.swap(rank, best);
        let piv = rows[rank][col];
        for v in rows[rank].iter_mut() {
            *v /= piv;
        }
        let pivot_row = rows[rank].clone();
        for (r, row) in rows.iter_mut().enumerate() {
            if r != rank {
                let f = row[col];
                if f != 0.0 {
                    for (v, p) in row.iter_mut().zip(&pivot_row) {
                        *v -= f * p;
                    }
                }
            }
        }
        pivot_row_of_col[col] = Some(rank);
        rank += 1;
    }

    let free_cols: Vec<usize> = (0..n).filter(|&c| pivot_row_of_col[c].is_none()).collect();
    let var_determined = |col: usize| -> bool {
        match pivot_row_of_col[col] {
            Some(r) => free_cols.iter().all(|&f| rows[r][f].abs() <= 1e-5),
            None => false,
        }
    };

    let point_determined = (0..points.len())
        .map(|i| match point_dof[i] {
            None => true,
            Some(c) => var_determined(c) && var_determined(c + 1),
        })
        .collect();
    let radius_determined = (0..curves.len())
        .map(|ci| match circle_dof[ci] {
            None => true,
            Some(c) => var_determined(c),
        })
        .collect();

    Some(SketchDofReport {
        free_variables: n,
        rank,
        redundant_equations: nonzero_rows.saturating_sub(rank),
        point_determined,
        radius_determined,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn test_fix_point_zero_movement() {
        let mut pts = vec![DVec2::new(10.0, 20.0), DVec2::new(30.0, 40.0)];
        let mut curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::new(10.0, 20.0) },
            SketchConstraint::Horizontal { p0: 0, p1: 1 },
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 50);
        assert!(res < 1e-6);
        assert!((pts[0].x - 10.0).abs() < 1e-6);
        assert!((pts[0].y - 20.0).abs() < 1e-6);
        assert!((pts[1].y - 20.0).abs() < 1e-6);
    }

    #[test]
    fn test_parallel_constraint() {
        let mut pts = vec![
            DVec2::new(0.0, 0.0), DVec2::new(10.0, 0.0),
            DVec2::new(0.0, 10.0), DVec2::new(5.0, 15.0),
        ];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::FixPoint { pt_idx: 1, target_uv: DVec2::new(10.0, 0.0) },
            SketchConstraint::FixPoint { pt_idx: 2, target_uv: DVec2::new(0.0, 10.0) },
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 50);
        assert!(res < 1e-6);
        assert!((pts[3].y - 10.0).abs() < 1e-5);
    }

    #[test]
    fn test_midpoint_constraint() {
        let mut pts = vec![
            DVec2::new(0.0, 0.0), DVec2::new(20.0, 0.0),
            DVec2::new(5.0, 10.0),
        ];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
        ];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::FixPoint { pt_idx: 1, target_uv: DVec2::new(20.0, 0.0) },
            SketchConstraint::Midpoint { pt_idx: 2, curve_id: 1 },
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 50);
        assert!(res < 1e-6);
        assert!((pts[2].x - 10.0).abs() < 1e-5);
        assert!(pts[2].y.abs() < 1e-5);
    }

    #[test]
    fn test_classify_sketch_status() {
        let pts = vec![DVec2::new(0.0, 0.0), DVec2::new(10.0, 0.0)];
        let curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::FixPoint { pt_idx: 1, target_uv: DVec2::new(10.0, 0.0) },
        ];
        let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &constraints);
        assert_eq!(pt_stat[0], EntityConstraintStatus::FullyConstrained);
        assert_eq!(pt_stat[1], EntityConstraintStatus::FullyConstrained);
        assert_eq!(cv_stat[0], EntityConstraintStatus::FullyConstrained);
    }

    #[test]
    fn test_concentric_circle_offset_solve_and_classification() {
        let mut pts = vec![DVec2::new(0.0, 0.0), DVec2::new(0.0, 0.0)];
        let mut curves = vec![
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 20.0 },
            SketchCurve::Circle { id: 2, center_idx: 1, radius_mm: 10.0 },
        ];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::Concentric { curve_a: 1, curve_b: 2 },
            SketchConstraint::Dimension {
                id: 10,
                kind: DimensionKind::Radius { curve_id: 1 },
                value_mm: 20.0,
                label_pos_uv: DVec2::new(20.0, 0.0),
                driven: false,
                tolerance: None,
                expression: None,
            },
            SketchConstraint::Dimension {
                id: 11,
                kind: DimensionKind::CircleCircleDistance {
                    circle_a: 1,
                    circle_b: 2,
                    anchor_a: 0,
                    anchor_b: 0,
                },
                value_mm: 5.0,
                label_pos_uv: DVec2::new(17.5, 0.0),
                driven: false,
                tolerance: None,
                expression: None,
            },
        ];

        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 50);
        assert!(res < 1e-4, "Residual should be close to zero, got {res}");

        let r1 = curves[0].radius(&pts).unwrap();
        let r2 = curves[1].radius(&pts).unwrap();
        assert!(((r1 - r2).abs() - 5.0).abs() < 1e-4, "Expected offset |r1 - r2| == 5.0, got r1={r1}, r2={r2}");

        let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &constraints);
        assert_eq!(pt_stat[0], EntityConstraintStatus::FullyConstrained, "Center 0 should be FullyConstrained");
        assert_eq!(pt_stat[1], EntityConstraintStatus::FullyConstrained, "Center 1 should be FullyConstrained");
        assert_eq!(cv_stat[0], EntityConstraintStatus::FullyConstrained, "Circle 1 should be FullyConstrained");
        assert_eq!(cv_stat[1], EntityConstraintStatus::FullyConstrained, "Circle 2 should be FullyConstrained");
        assert_ne!(cv_stat[0], EntityConstraintStatus::OverConstrained);
        assert_ne!(cv_stat[1], EntityConstraintStatus::OverConstrained);
    }

    #[test]
    fn test_point_at_origin_not_blindly_locked() {
        let pts = vec![DVec2::new(0.0, 0.0), DVec2::new(10.0, 0.0)];
        let curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let constraints = vec![
            SketchConstraint::Dimension {
                id: 101,
                kind: DimensionKind::Direct { p0: 0, p1: 1 },
                value_mm: 10.0,
                label_pos_uv: DVec2::new(5.0, 0.0),
                driven: false,
                tolerance: None,
                expression: None,
            },
        ];
        let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &constraints);
        assert_eq!(pt_stat[0], EntityConstraintStatus::UnderConstrained, "Origin point without FixPoint must be UnderConstrained");
        assert_eq!(cv_stat[0], EntityConstraintStatus::UnderConstrained);
    }

    #[test]
    fn test_arc_with_radius_discrepancy_does_not_turn_unrelated_constraints_red() {
        // Point 0 = arc start (0, 0), Point 1 = arc end (20, 1), Point 2 = arc center (10, 10)
        // ds != de (radius discrepancy > 0.25 mm).
        // Line 2 from Point 3 (0, 30) to Point 4 (20, 30) with Horizontal constraint.
        let mut pts = vec![
            DVec2::new(0.0, 0.0),   // 0
            DVec2::new(20.0, 1.0),  // 1
            DVec2::new(10.0, 10.0), // 2
            DVec2::new(0.0, 30.0),  // 3
            DVec2::new(20.0, 30.0), // 4
        ];
        let mut curves = vec![
            SketchCurve::Arc { id: 1, center_idx: 2, start_idx: 0, end_idx: 1, ccw: true },
            SketchCurve::Line { id: 2, start_idx: 3, end_idx: 4 },
        ];
        let constraints = vec![
            SketchConstraint::Horizontal { p0: 3, p1: 4 },
        ];

        // Before solving, the arc has ds != de > 0.25 mm.
        // Classify sketch status: the Horizontal constraint on line 2 MUST NOT be OverConstrained!
        let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &constraints);
        assert_ne!(
            cv_stat[1],
            EntityConstraintStatus::OverConstrained,
            "Line 2 with satisfied Horizontal constraint should not be OverConstrained due to arc!"
        );
        assert_ne!(pt_stat[3], EntityConstraintStatus::OverConstrained);
        assert_ne!(pt_stat[4], EntityConstraintStatus::OverConstrained);

        // Now solve: the arc should converge in 1-2 steps
        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 10);
        assert!(res < 1e-4, "Arc equal radius and horizontal constraint should solve quickly, got {res}");
    }

    #[test]
    fn test_equal_constraint_convergence_and_classification() {
        let mut pts = vec![
            DVec2::new(0.0, 0.0),   // 0 (Line 1 start)
            DVec2::new(20.0, 0.0),  // 1 (Line 1 end)
            DVec2::new(0.0, 10.0),  // 2 (Line 2 start)
            DVec2::new(0.0, 35.0),  // 3 (Line 2 end, initial len 25 != 20)
        ];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        let constraints = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::new(0.0, 0.0) },
            SketchConstraint::FixPoint { pt_idx: 1, target_uv: DVec2::new(20.0, 0.0) },
            SketchConstraint::FixPoint { pt_idx: 2, target_uv: DVec2::new(0.0, 10.0) },
            SketchConstraint::Vertical { p0: 2, p1: 3 },
            SketchConstraint::Equal { curve_a: 1, curve_b: 2 },
        ];

        let res = solve_sketch_constraints(&mut pts, &mut curves, &constraints, 20);
        assert!(res < 1e-4, "Equal constraint should converge quickly, got {res}");

        // Line 2 length should be 20.0 (pts[3].y should be 30.0)
        assert!((pts[3].y - 30.0).abs() < 1e-3);
        assert!((pts[3].x - 0.0).abs() < 1e-3);

        // Classification: Line 1 and Line 2 must be FullyConstrained, with no OverConstrained
        let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &constraints);
        assert_eq!(cv_stat[0], EntityConstraintStatus::FullyConstrained);
        assert_eq!(cv_stat[1], EntityConstraintStatus::FullyConstrained);
        assert_eq!(pt_stat[0], EntityConstraintStatus::FullyConstrained);
        assert_eq!(pt_stat[1], EntityConstraintStatus::FullyConstrained);
        assert_eq!(pt_stat[2], EntityConstraintStatus::FullyConstrained);
        assert_eq!(pt_stat[3], EntityConstraintStatus::FullyConstrained);
    }

    // ---------------------------------------------------------------------------------------
    // Regular polygon constraint set (mirrors the client polygon tool)
    // ---------------------------------------------------------------------------------------

    fn dim(id: u32, kind: DimensionKind, value_mm: f64) -> SketchConstraint {
        SketchConstraint::Dimension {
            id,
            kind,
            value_mm,
            label_pos_uv: DVec2::ZERO,
            driven: false,
            tolerance: None,
            expression: None,
        }
    }

    /// Builds an n-gon around point 0 (center) with a construction circle (id 1) and sides 2..2+n.
    #[allow(clippy::type_complexity)]
    fn regular_polygon(
        n: usize,
        r: f64,
        inscribed: bool,
    ) -> (Vec<DVec2>, Vec<SketchCurve>, Vec<SketchConstraint>, Vec<u32>, Vec<usize>) {
        let mut pts = vec![DVec2::new(3.0, -2.0)];
        let r_corner = if inscribed { r } else { r / (std::f64::consts::PI / n as f64).cos() };
        let mut curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: r_corner }];
        let mut verts = Vec::new();
        for i in 0..n {
            let a = 0.3 + i as f64 * std::f64::consts::TAU / n as f64;
            verts.push(pts.len());
            pts.push(pts[0] + DVec2::new(a.cos(), a.sin()) * r_corner);
        }
        let mut sides = Vec::new();
        for i in 0..n {
            let id = 2 + i as u32;
            curves.push(SketchCurve::Line { id, start_idx: verts[i], end_idx: verts[(i + 1) % n] });
            sides.push(id);
        }
        let incircle = (!inscribed).then(|| {
            curves.push(SketchCurve::Circle { id: 1000, center_idx: 0, radius_mm: r });
            1000
        });
        let constraints = regular_polygon_constraints(&sides, &verts, 1, incircle);
        (pts, curves, constraints, sides, verts)
    }

    fn side_lengths(pts: &[DVec2], curves: &[SketchCurve], sides: &[u32]) -> Vec<f64> {
        sides
            .iter()
            .map(|id| match curves.iter().find(|c| c.id() == *id) {
                Some(SketchCurve::Line { start_idx, end_idx, .. }) => (pts[*end_idx] - pts[*start_idx]).length(),
                _ => f64::NAN,
            })
            .collect()
    }

    #[test]
    fn test_polygon_stays_regular_when_one_side_is_dimensioned() {
        for (n, inscribed) in [(6, true), (5, true), (3, true), (6, false), (5, false), (8, false)] {
            let (mut pts, mut curves, mut cons, sides, verts) = regular_polygon(n, 10.0, inscribed);
            let s0 = match curves[1] {
                SketchCurve::Line { start_idx, end_idx, .. } => (start_idx, end_idx),
                _ => unreachable!(),
            };
            cons.push(dim(100, DimensionKind::Direct { p0: s0.0, p1: s0.1 }, 25.0));
            let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 120);
            assert!(res < 1e-6, "n={n} inscribed={inscribed}: residual {res}");
            for l in side_lengths(&pts, &curves, &sides) {
                assert!((l - 25.0).abs() < 1e-5, "n={n} inscribed={inscribed}: side {l} != 25");
            }
            // All vertices equidistant from the center => still a regular polygon.
            let rc: Vec<f64> = verts.iter().map(|&v| (pts[v] - pts[0]).length()).collect();
            for w in rc.windows(2) {
                assert!((w[0] - w[1]).abs() < 1e-5, "n={n} inscribed={inscribed}: irregular {rc:?}");
            }
            let expected_corner = 25.0 / (2.0 * (std::f64::consts::PI / n as f64).sin());
            assert!((rc[0] - expected_corner).abs() < 1e-4, "n={n}: corner radius {} != {expected_corner}", rc[0]);
        }
    }

    #[test]
    fn test_polygon_constraint_set_is_independent_and_fully_defined() {
        for (n, inscribed) in [(6, true), (4, true), (3, true), (7, false), (4, false)] {
            let (mut pts, mut curves, mut cons, _sides, _verts) = regular_polygon(n, 12.0, inscribed);
            solve_sketch_constraints(&mut pts, &mut curves, &cons, 60);

            // Free polygon: center (2) + size (1) + rotation (1) = 4 DOF, no redundant equations.
            let rep = analyze_sketch_dof(&pts, &curves, &cons).expect("small sketch is analysed");
            assert_eq!(rep.redundant_equations, 0, "n={n} inscribed={inscribed}: redundant polygon constraints");
            assert_eq!(rep.remaining_dofs(), 4, "n={n} inscribed={inscribed}: {rep:?}");

            // Position + one size dimension + orientation => fully defined, still no redundancy.
            let (a, b) = match curves[1] {
                SketchCurve::Line { start_idx, end_idx, .. } => (start_idx, end_idx),
                _ => unreachable!(),
            };
            let len = (pts[b] - pts[a]).length();
            cons.push(SketchConstraint::FixPoint { pt_idx: 0, target_uv: pts[0] });
            cons.push(dim(100, DimensionKind::Direct { p0: a, p1: b }, len));
            cons.push(SketchConstraint::Horizontal { p0: a, p1: b });
            let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 60);
            assert!(res < 1e-6);
            let rep = analyze_sketch_dof(&pts, &curves, &cons).unwrap();
            assert_eq!(rep.redundant_equations, 0, "n={n}: {rep:?}");
            assert_eq!(rep.remaining_dofs(), 0, "n={n}: {rep:?}");
            let (pt_stat, cv_stat) = classify_sketch_status(&pts, &curves, &cons);
            assert!(pt_stat.iter().all(|s| *s == EntityConstraintStatus::FullyConstrained), "n={n}: {pt_stat:?}");
            assert!(cv_stat.iter().all(|s| *s == EntityConstraintStatus::FullyConstrained), "n={n}: {cv_stat:?}");
        }
    }

    #[test]
    fn test_circumscribed_polygon_driven_by_across_flats_diameter() {
        let (mut pts, mut curves, mut cons, sides, _verts) = regular_polygon(6, 10.0, false);
        cons.push(dim(100, DimensionKind::Diameter { curve_id: 1000 }, 30.0));
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 100);
        assert!(res < 1e-6, "residual {res}");
        let expected_side = 30.0 * (std::f64::consts::PI / 6.0).tan();
        for l in side_lengths(&pts, &curves, &sides) {
            assert!((l - expected_side).abs() < 1e-5, "side {l} != {expected_side}");
        }
    }

    #[test]
    fn test_polygon_driven_by_circle_diameter() {
        let (mut pts, mut curves, mut cons, sides, _verts) = regular_polygon(6, 10.0, true);
        cons.push(dim(100, DimensionKind::Diameter { curve_id: 1 }, 40.0));
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 100);
        assert!(res < 1e-6, "residual {res}");
        for l in side_lengths(&pts, &curves, &sides) {
            assert!((l - 20.0).abs() < 1e-5, "hexagon side must equal radius 20, got {l}");
        }
    }

    // ---------------------------------------------------------------------------------------
    // External (projected) references are fixed solver inputs
    // ---------------------------------------------------------------------------------------

    #[test]
    fn test_external_reference_line_is_fixed_input_and_followed_after_refresh() {
        // Points 0,1: projected reference edge (FixCurve). Points 2,3: user line.
        let mut pts = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(100.0, 0.0),
            DVec2::new(10.0, 7.0),
            DVec2::new(60.0, 9.0),
        ];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        let cons = vec![
            SketchConstraint::FixCurve { curve_id: 1 },
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
            dim(1, DimensionKind::LineLineDistance { line_a: 1, line_b: 2 }, 15.0),
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 80);
        assert!(res < 1e-6);
        assert_eq!(pts[0], DVec2::new(0.0, 0.0), "reference geometry must never move");
        assert_eq!(pts[1], DVec2::new(100.0, 0.0));
        assert!((pts[2].y - 15.0).abs() < 1e-5 && (pts[3].y - 15.0).abs() < 1e-5);

        // Upstream geometry changed: the kernel rewrites the reference coordinates, sketch re-solves.
        pts[0] = DVec2::new(0.0, 5.0);
        pts[1] = DVec2::new(100.0, 5.0);
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 80);
        assert!(res < 1e-6);
        assert!((pts[2].y - 20.0).abs() < 1e-5 && (pts[3].y - 20.0).abs() < 1e-5, "{pts:?}");

        // The reference contributes no DOF and its points report as determined.
        let rep = analyze_sketch_dof(&pts, &curves, &cons).unwrap();
        assert!(rep.point_determined[0] && rep.point_determined[1]);
        assert!(!rep.point_determined[2], "user line can still slide along the reference");
    }

    #[test]
    fn test_external_reference_circle_radius_is_not_a_variable() {
        let mut pts = vec![DVec2::new(0.0, 0.0), DVec2::new(30.0, 4.0)];
        let mut curves = vec![
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 12.0 },
            SketchCurve::Circle { id: 2, center_idx: 1, radius_mm: 5.0 },
        ];
        let cons = vec![
            SketchConstraint::FixCurve { curve_id: 1 },
            SketchConstraint::Concentric { curve_a: 1, curve_b: 2 },
            SketchConstraint::Equal { curve_a: 1, curve_b: 2 },
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 80);
        assert!(res < 1e-6);
        assert_eq!(curves[0], SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 12.0 });
        assert!((curves[1].radius(&pts).unwrap() - 12.0).abs() < 1e-6);
        assert!(pts[1].length() < 1e-6);
    }

    // ---------------------------------------------------------------------------------------
    // Robustness: degenerate geometry, NaN, divergence
    // ---------------------------------------------------------------------------------------

    #[test]
    fn test_degenerate_geometry_never_panics_or_produces_nan() {
        // Zero-length lines, coincident arc endpoints, arc whose center sits on its endpoints.
        let mut pts = vec![
            DVec2::new(1.0, 1.0),
            DVec2::new(1.0, 1.0),
            DVec2::new(5.0, 5.0),
            DVec2::new(5.0, 5.0),
            DVec2::new(5.0, 5.0),
        ];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
            SketchCurve::Arc { id: 3, center_idx: 4, start_idx: 2, end_idx: 3, ccw: true },
            SketchCurve::Circle { id: 4, center_idx: 0, radius_mm: 0.0 },
        ];
        let cons = vec![
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
            SketchConstraint::Equal { curve_a: 1, curve_b: 2 },
            SketchConstraint::Tangent { curve_a: 1, curve_b: 3 },
            SketchConstraint::Tangent { curve_a: 3, curve_b: 4 },
            SketchConstraint::Symmetric { p0: 0, p1: 2, axis_curve_id: 1 },
            SketchConstraint::PointOnCurve { pt_idx: 0, curve_id: 2 },
            dim(1, DimensionKind::Angle { line_a: 1, line_b: 2 }, 30.0),
            dim(2, DimensionKind::LineLineDistance { line_a: 1, line_b: 2 }, 3.0),
            dim(3, DimensionKind::CircleLineDistance { circle_id: 4, line_id: 1, circle_anchor: 2 }, 2.0),
            // Stale indices / ids must be ignored, not panic.
            SketchConstraint::Coincident { p0: 0, p1: 99 },
            SketchConstraint::Equal { curve_a: 1, curve_b: 77 },
            dim(4, DimensionKind::Direct { p0: 50, p1: 1 }, 3.0),
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 60);
        assert!(!res.is_nan());
        assert!(pts.iter().all(|p| p.is_finite()), "{pts:?}");
        let _ = classify_sketch_status(&pts, &curves, &cons);
        let _ = solve_sketch_with_drag(&mut pts, &mut curves, &cons, &[(0, DVec2::new(3.0, 3.0)), (42, DVec2::ZERO)], 20);
        assert!(pts.iter().all(|p| p.is_finite()), "{pts:?}");
    }

    #[test]
    fn test_nan_input_is_sanitised() {
        let mut pts = vec![DVec2::new(f64::NAN, 0.0), DVec2::new(10.0, 3.0)];
        let mut curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let cons = vec![SketchConstraint::Horizontal { p0: 0, p1: 1 }];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 30);
        assert!(res.is_finite() && res < 1e-6, "{res}");
        assert!(pts.iter().all(|p| p.is_finite()));
        // NaN drag targets are ignored.
        let res = solve_sketch_with_drag(&mut pts, &mut curves, &cons, &[(1, DVec2::new(f64::NAN, 1.0))], 20);
        assert!(res.is_finite());
        assert!(pts.iter().all(|p| p.is_finite()));
    }

    /// Mistyping 4440 for 44 and correcting it to 40 must end at 40, not somewhere in between.
    #[test]
    fn a_dimension_changed_by_metres_is_met_and_comes_back() {
        for anchored in [true, false] {
            let mut pts = vec![DVec2::new(0.0, 0.0), DVec2::new(44.0, 0.0), DVec2::new(44.0, 26.0), DVec2::new(0.0, 26.0)];
            let mut curves: Vec<SketchCurve> =
                (0..4).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % 4 }).collect();
            let mut cons = vec![
                SketchConstraint::Horizontal { p0: 0, p1: 1 },
                SketchConstraint::Vertical { p0: 1, p1: 2 },
                SketchConstraint::Horizontal { p0: 2, p1: 3 },
                SketchConstraint::Vertical { p0: 3, p1: 0 },
            ];
            if anchored {
                cons.push(SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO });
            }
            for want in [4440.0, 40.0, 25_000.0, 1.0] {
                let mut all = cons.clone();
                all.push(dim(9, DimensionKind::Direct { p0: 0, p1: 1 }, want));
                let res = solve_sketch_constraints(&mut pts, &mut curves, &all, 30);
                assert!(res < 1e-6, "{want} (anchored {anchored}): residual {res}");
                assert!(((pts[1] - pts[0]).length() - want).abs() < 1e-6, "{want}: {pts:?}");
                assert!(((pts[2] - pts[1]).length() - 26.0).abs() < 1e-3, "the other side keeps its length: {pts:?}");
            }
        }
    }

    #[test]
    fn test_impossible_drag_restores_last_good_state() {
        // Fully constrained right triangle; dragging a vertex must not distort it.
        let mut pts = vec![DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0), DVec2::new(0.0, 30.0)];
        let mut curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Line { id: 3, start_idx: 2, end_idx: 0 },
        ];
        let cons = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::Horizontal { p0: 0, p1: 1 },
            SketchConstraint::Vertical { p0: 2, p1: 0 },
            dim(1, DimensionKind::Direct { p0: 0, p1: 1 }, 40.0),
            dim(2, DimensionKind::Direct { p0: 0, p1: 2 }, 30.0),
        ];
        let before = pts.clone();
        let res = solve_sketch_with_drag(&mut pts, &mut curves, &cons, &[(1, DVec2::new(400.0, 900.0))], 36);
        assert!(res < 1e-5, "constraints must stay satisfied after an impossible drag, got {res}");
        for (a, b) in pts.iter().zip(&before) {
            assert!((*a - *b).length() < 1e-4, "fully constrained sketch moved: {pts:?}");
        }
    }

    #[test]
    fn test_soft_radius_spring_does_not_fight_hard_constraints() {
        // A construction circle without a radius dimension must follow a driving dimension exactly.
        let mut pts = vec![DVec2::ZERO, DVec2::new(10.0, 0.0)];
        let mut curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }];
        let cons = vec![
            SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::ZERO },
            SketchConstraint::PointOnCurve { pt_idx: 1, curve_id: 1 },
            dim(1, DimensionKind::Direct { p0: 0, p1: 1 }, 35.0),
        ];
        let res = solve_sketch_constraints(&mut pts, &mut curves, &cons, 60);
        assert!(res < 1e-7, "{res}");
        assert!((curves[0].radius(&pts).unwrap() - 35.0).abs() < 1e-6);
    }
}

