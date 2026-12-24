#![forbid(unsafe_code)]

use glam::DVec2;
use serde::{Deserialize, Serialize};

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SketchCurve {
    Line { id: u32, start_idx: usize, end_idx: usize },
    Circle { id: u32, center_idx: usize, radius_mm: f64 },
    Arc { id: u32, center_idx: usize, start_idx: usize, end_idx: usize, ccw: bool },
}

impl SketchCurve {
    pub fn id(&self) -> u32 {
        match *self {
            Self::Line { id, .. } | Self::Circle { id, .. } | Self::Arc { id, .. } => id,
        }
    }

    pub fn center_idx(&self) -> Option<usize> {
        match *self {
            Self::Circle { center_idx, .. } | Self::Arc { center_idx, .. } => Some(center_idx),
            Self::Line { .. } => None,
        }
    }

    pub fn radius(&self, points: &[DVec2]) -> Option<f64> {
        match *self {
            Self::Circle { radius_mm, .. } => Some(radius_mm),
            Self::Arc { center_idx, start_idx, end_idx, .. } => {
                if center_idx < points.len() && start_idx < points.len() && end_idx < points.len() {
                    let c = points[center_idx];
                    Some(0.5 * ((points[start_idx] - c).length() + (points[end_idx] - c).length()))
                } else {
                    None
                }
            }
            Self::Line { .. } => None,
        }
    }

    pub fn sample_polyline(&self, points: &[DVec2], circle_segs: usize) -> Vec<DVec2> {
        match *self {
            Self::Line { start_idx, end_idx, .. } => {
                if start_idx < points.len() && end_idx < points.len() {
                    vec![points[start_idx], points[end_idx]]
                } else {
                    Vec::new()
                }
            }
            Self::Circle { center_idx, radius_mm, .. } => {
                if center_idx >= points.len() { return Vec::new(); }
                let (c, r, n) = (points[center_idx], radius_mm.max(0.0), circle_segs.max(16));
                let mut poly = Vec::with_capacity(n + 1);
                for i in 0..=n {
                    let theta = 2.0 * std::f64::consts::PI * (i as f64) / (n as f64);
                    poly.push(c + DVec2::new(theta.cos(), theta.sin()) * r);
                }
                poly
            }
            Self::Arc { center_idx, start_idx, end_idx, ccw, .. } => {
                if center_idx >= points.len() || start_idx >= points.len() || end_idx >= points.len() {
                    return Vec::new();
                }
                let c = points[center_idx];
                let (ps, pe) = (points[start_idx], points[end_idx]);
                let rs = (ps - c).length();
                let re = (pe - c).length();
                if rs < 1e-9 || re < 1e-9 { return vec![ps, pe]; }
                let a0 = (ps.y - c.y).atan2(ps.x - c.x);
                let a1 = (pe.y - c.y).atan2(pe.x - c.x);
                let mut diff = a1 - a0;
                let two_pi = 2.0 * std::f64::consts::PI;
                if ccw { while diff <= 0.0 { diff += two_pi; } } else { while diff >= 0.0 { diff -= two_pi; } }
                let n = ((circle_segs.max(16) as f64) * (diff.abs() / two_pi)).ceil().max(4.0) as usize;
                let mut poly = Vec::with_capacity(n + 1);
                poly.push(ps);
                for i in 1..n {
                    let t = i as f64 / n as f64;
                    let r = (1.0 - t) * rs + t * re;
                    let angle = a0 + t * diff;
                    poly.push(c + DVec2::new(angle.cos(), angle.sin()) * r);
                }
                poly.push(pe);
                poly
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DimensionKind {
    Horizontal { p0: usize, p1: usize },
    Vertical { p0: usize, p1: usize },
    Direct { p0: usize, p1: usize },
    Diameter { curve_id: u32 },
    Radius { curve_id: u32 },
    /// Perpendicular distance between two parallel lines (mm).
    LineLineDistance { line_a: u32, line_b: u32 },
    /// Perpendicular distance from `pt_idx` to infinite line `line_id` (mm).
    LinePointDistance { line_id: u32, pt_idx: usize },
    /// Distance from a circle/arc (center or outer/inner perimeter) to a line (`mm`).
    /// `circle_anchor`: `0` = Center, `1` = Minimum (inner), `2` = Maximum (outer OD).
    CircleLineDistance { circle_id: u32, line_id: u32, circle_anchor: u8 },
    /// Distance from a circle/arc (center or outer/inner perimeter) to a point (`mm`).
    CirclePointDistance { circle_id: u32, pt_idx: usize, circle_anchor: u8 },
    /// Distance between two circles/arcs (center-to-center, min gap, or max outer OD span).
    CircleCircleDistance { circle_a: u32, circle_b: u32, anchor_a: u8, anchor_b: u8 },
    /// Interior/acute or supplementary angle between two lines in DEGREES (`0.0..=180.0`).
    Angle { line_a: u32, line_b: u32 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SketchConstraint {
    FixPoint { pt_idx: usize, target_uv: DVec2 },
    FixCurve { curve_id: u32 },
    Coincident { p0: usize, p1: usize },
    PointOnCurve { pt_idx: usize, curve_id: u32 },
    Concentric { curve_a: u32, curve_b: u32 },
    Horizontal { p0: usize, p1: usize },
    Vertical { p0: usize, p1: usize },
    Parallel { curve_a: u32, curve_b: u32 },
    Midpoint { pt_idx: usize, curve_id: u32 },
    Tangent { curve_a: u32, curve_b: u32 },
    Equal { curve_a: u32, curve_b: u32 },
    Symmetric { p0: usize, p1: usize, axis_curve_id: u32 },
    Dimension {
        id: u32,
        kind: DimensionKind,
        /// Target value (`mm` for linear/radial/diametral, `deg` for `DimensionKind::Angle`).
        value_mm: f64,
        label_pos_uv: DVec2,
        #[serde(default)]
        driven: bool,
        #[serde(default)]
        tolerance: Option<String>,
        #[serde(default)]
        expression: Option<String>,
    },
}

pub fn is_curve_fixed(curve_id: u32, constraints: &[SketchConstraint]) -> bool {
    constraints.iter().any(|c| matches!(c, SketchConstraint::FixCurve { curve_id: cid } if *cid == curve_id))
}

pub fn is_point_fixed(pt_idx: usize, curves: &[SketchCurve], constraints: &[SketchConstraint]) -> bool {
    for c in constraints {
        match c {
            SketchConstraint::FixPoint { pt_idx: p, .. } if *p == pt_idx => return true,
            SketchConstraint::FixCurve { curve_id } => {
                if let Some(cv) = curves.iter().find(|cv| cv.id() == *curve_id) {
                    match *cv {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            if start_idx == pt_idx || end_idx == pt_idx { return true; }
                        }
                        SketchCurve::Circle { center_idx, .. } => {
                            if center_idx == pt_idx { return true; }
                        }
                        SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                            if center_idx == pt_idx || start_idx == pt_idx || end_idx == pt_idx { return true; }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

pub fn measure_dimension(kind: DimensionKind, points: &[DVec2], curves: &[SketchCurve]) -> Option<f64> {
    match kind {
        DimensionKind::Horizontal { p0, p1 } => {
            (p0 < points.len() && p1 < points.len()).then(|| (points[p1].x - points[p0].x).abs())
        }
        DimensionKind::Vertical { p0, p1 } => {
            (p0 < points.len() && p1 < points.len()).then(|| (points[p1].y - points[p0].y).abs())
        }
        DimensionKind::Direct { p0, p1 } => {
            (p0 < points.len() && p1 < points.len()).then(|| (points[p1] - points[p0]).length())
        }
        DimensionKind::Diameter { curve_id } => {
            curves.iter().find(|c| c.id() == curve_id).and_then(|c| c.radius(points)).map(|r| 2.0 * r)
        }
        DimensionKind::Radius { curve_id } => {
            curves.iter().find(|c| c.id() == curve_id).and_then(|c| c.radius(points))
        }
        DimensionKind::LineLineDistance { line_a, line_b } => {
            let ca = curves.iter().find(|c| c.id() == line_a)?;
            let cb = curves.iter().find(|c| c.id() == line_b)?;
            if let (
                SketchCurve::Line { start_idx: sa, end_idx: ea, .. },
                SketchCurve::Line { start_idx: sb, end_idx: eb, .. },
            ) = (*ca, *cb) && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len() {
                let start_a = points[sa];
                let end_a = points[ea];
                let start_b = points[sb];
                let end_b = points[eb];
                let va = end_a - start_a;
                let len_a = va.length();
                if len_a < 1e-9 { return None; }
                let t_a = va / len_a;
                let n_a = DVec2::new(-t_a.y, t_a.x);
                let mid_b = 0.5 * (start_b + end_b);
                Some(((mid_b - start_a).dot(n_a)).abs())
            } else {
                None
            }
        }
        DimensionKind::LinePointDistance { line_id, pt_idx } => {
            if pt_idx >= points.len() { return None; }
            let c = curves.iter().find(|c| c.id() == line_id)?;
            if let SketchCurve::Line { start_idx: s, end_idx: e, .. } = *c && s < points.len() && e < points.len() {
                let start = points[s];
                let end = points[e];
                let v = end - start;
                let len = v.length();
                if len < 1e-9 { return None; }
                let t = v / len;
                let n = DVec2::new(-t.y, t.x);
                Some(((points[pt_idx] - start).dot(n)).abs())
            } else {
                None
            }
        }
        DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
            let circ = curves.iter().find(|c| c.id() == circle_id)?;
            let line = curves.iter().find(|c| c.id() == line_id)?;
            let c_idx = circ.center_idx()?;
            let r = circ.radius(points)?;
            if c_idx >= points.len() { return None; }
            if let SketchCurve::Line { start_idx: s, end_idx: e, .. } = *line && s < points.len() && e < points.len() {
                let start = points[s];
                let end = points[e];
                let v = end - start;
                let len = v.length();
                if len < 1e-9 { return None; }
                let t = v / len;
                let n = DVec2::new(-t.y, t.x);
                let d_center = ((points[c_idx] - start).dot(n)).abs();
                Some(match circle_anchor {
                    1 => (d_center - r).abs(),
                    2 => d_center + r,
                    _ => d_center,
                })
            } else {
                None
            }
        }
        DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
            if pt_idx >= points.len() { return None; }
            let circ = curves.iter().find(|c| c.id() == circle_id)?;
            let c_idx = circ.center_idx()?;
            let r = circ.radius(points)?;
            if c_idx >= points.len() { return None; }
            let d_center = (points[c_idx] - points[pt_idx]).length();
            Some(match circle_anchor {
                1 => (d_center - r).abs(),
                2 => d_center + r,
                _ => d_center,
            })
        }
        DimensionKind::CircleCircleDistance { circle_a, circle_b, anchor_a, anchor_b } => {
            let ca = curves.iter().find(|c| c.id() == circle_a)?;
            let cb = curves.iter().find(|c| c.id() == circle_b)?;
            let (ia, ib) = (ca.center_idx()?, cb.center_idx()?);
            let (ra, rb) = (ca.radius(points)?, cb.radius(points)?);
            if ia >= points.len() || ib >= points.len() { return None; }
            let d_center = (points[ib] - points[ia]).length();
            if d_center < 1e-4 {
                return Some((ra - rb).abs());
            }
            let mut d = d_center;
            if anchor_a == 1 { d -= ra; } else if anchor_a == 2 { d += ra; }
            if anchor_b == 1 { d -= rb; } else if anchor_b == 2 { d += rb; }
            Some(d.abs())
        }
        DimensionKind::Angle { line_a, line_b } => {
            measure_angle_between_lines_at(points, curves, line_a, line_b, None)
        }
    }
}

pub fn measure_angle_between_lines_at(
    points: &[DVec2],
    curves: &[SketchCurve],
    line_a: u32,
    line_b: u32,
    label_uv: Option<DVec2>,
) -> Option<f64> {
    let ca = curves.iter().find(|c| c.id() == line_a)?;
    let cb = curves.iter().find(|c| c.id() == line_b)?;
    if let (
        SketchCurve::Line { start_idx: sa, end_idx: ea, .. },
        SketchCurve::Line { start_idx: sb, end_idx: eb, .. },
    ) = (*ca, *cb) && sa < points.len() && ea < points.len() && sb < points.len() && eb < points.len() {
        let (a0, a1) = (points[sa], points[ea]);
        let (b0, b1) = (points[sb], points[eb]);
        let va = a1 - a0;
        let vb = b1 - b0;
        let denom = va.perp_dot(vb);
        let len_a = va.length();
        let len_b = vb.length();
        if len_a < 1e-9 || len_b < 1e-9 {
            return None;
        }

        // Parallel or collinear lines
        if denom.abs() < 1e-9 {
            return Some(0.0);
        }

        // Intersection point p_int: a0 + t * va = b0 + s * vb
        let t = (b0 - a0).perp_dot(vb) / denom;
        let p_int = a0 + va * t;

        let (ua, ub) = if let Some(luv) = label_uv {
            let v_lab = luv - p_int;
            if v_lab.length_squared() > 1e-12 {
                let sgn_a = if v_lab.dot(va) >= 0.0 { 1.0 } else { -1.0 };
                let sgn_b = if v_lab.dot(vb) >= 0.0 { 1.0 } else { -1.0 };
                (sgn_a * (va / len_a), sgn_b * (vb / len_b))
            } else {
                default_line_directions(a0, a1, b0, b1, p_int, va, vb, len_a, len_b)
            }
        } else {
            default_line_directions(a0, a1, b0, b1, p_int, va, vb, len_a, len_b)
        };

        let cos_val = ua.dot(ub).clamp(-1.0, 1.0);
        Some(cos_val.acos().to_degrees())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn default_line_directions(
    a0: DVec2, a1: DVec2, b0: DVec2, b1: DVec2,
    p_int: DVec2, va: DVec2, vb: DVec2, len_a: f64, len_b: f64,
) -> (DVec2, DVec2) {
    let mid_a = 0.5 * (a0 + a1);
    let mid_b = 0.5 * (b0 + b1);
    let ua = if (mid_a - p_int).length_squared() > 1e-8 {
        (mid_a - p_int).normalize()
    } else if (a1 - p_int).length_squared() > (a0 - p_int).length_squared() {
        (a1 - p_int).normalize()
    } else if (a0 - p_int).length_squared() > 1e-8 {
        (a0 - p_int).normalize()
    } else {
        va / len_a
    };

    let ub = if (mid_b - p_int).length_squared() > 1e-8 {
        (mid_b - p_int).normalize()
    } else if (b1 - p_int).length_squared() > (b0 - p_int).length_squared() {
        (b1 - p_int).normalize()
    } else if (b0 - p_int).length_squared() > 1e-8 {
        (b0 - p_int).normalize()
    } else {
        vb / len_b
    };
    (ua, ub)
}
