use inventia_math::{
    DVec2, DVec3, DimensionKind, GpuLineVertex, GpuMeshVertex, GpuPointSprite, PlaneFrame3, SketchConstraint,
    SketchCurve, SketchRegion, triangulate_ccw_polygon, triangulate_region,
};
use inventia_protocol::{RegionRef, SketchData};

use crate::scene_builder::{BuiltGpuGeometry, SketchOverlayInput, push_line};

pub fn append_sketch(
    out: &mut BuiltGpuGeometry,
    sketch: &SketchData,
    is_active: bool,
    overlay: &SketchOverlayInput<'_>,
) {
    if !is_active && !sketch.visible {
        return;
    }
    let frame = sketch.plane.frame();
    let lift = if is_active { frame.normal * 0.01 } else { frame.normal * 0.004 };

    let pt_scale = sketch_overlay_pt_scale(overlay_camera_distance(overlay));

    // Entities highlighted because the hovered constraint badge acts on them.
    let (constraint_hl_curves, constraint_hl_points): (Vec<u32>, Vec<usize>) = if is_active {
        overlay
            .hovered_constraint_idx
            .and_then(|ci| sketch.constraints.get(ci))
            .map(|c| {
                let mut cs = Vec::new();
                let mut ps = Vec::new();
                for e in constraint_target_entities(c, sketch) {
                    match e {
                        EntityKey::Curve(id) => cs.push(id),
                        EntityKey::Point(p) => ps.push(p),
                    }
                }
                (cs, ps)
            })
            .unwrap_or_default()
    } else {
        (Vec::new(), Vec::new())
    };

    // 1. Closed regions fill
    if !sketch.regions.is_empty() {
        for region in &sketch.regions {
            let rref = RegionRef {
                sketch_id: sketch.id,
                region_index: region.index,
                pin: Default::default(),
            };
            let is_sel = overlay.selected_regions.contains(&rref);
            let is_hov = overlay.hovered_region == Some(rref);

            let fill_color = if is_active {
                if is_hov || is_sel {
                    [0.30, 0.72, 1.0, 0.38]
                } else {
                    [0.22, 0.56, 0.96, 0.20]
                }
            } else if is_sel {
                [0.98, 0.62, 0.14, 0.42]
            } else if is_hov {
                [0.28, 0.76, 1.0, 0.35]
            } else {
                [0.22, 0.56, 0.96, 0.10]
            };

            for &tri in region_triangles(region).iter() {
                let base = out.alpha_verts.len() as u32;
                for uv in tri {
                    let p = (frame.to_world(uv) + lift).as_vec3();
                    let n = frame.normal.as_vec3();
                    out.alpha_verts.push(GpuMeshVertex {
                        pos_field: [p.x, p.y, p.z, 0.0],
                        normal_face: [n.x, n.y, n.z, 0.0],
                        color: fill_color,
                    });
                }
                out.alpha_indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
        }
    } else if is_active {
        let fill_color = [0.22, 0.56, 0.96, 0.22];
        for lp in &sketch.closed_loops {
            for tri in triangulate_ccw_polygon(lp) {
                let base = out.alpha_verts.len() as u32;
                for uv in tri {
                    let p = (frame.to_world(uv) + lift).as_vec3();
                    let n = frame.normal.as_vec3();
                    out.alpha_verts.push(GpuMeshVertex {
                        pos_field: [p.x, p.y, p.z, 0.0],
                        normal_face: [n.x, n.y, n.z, 0.0],
                        color: fill_color,
                    });
                }
                out.alpha_indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
        }
    }

    // 2. Curves wireframes & center markers
    let (pt_status, cv_status) = if is_active {
        cached_sketch_status(sketch)
    } else {
        (Vec::new(), Vec::new())
    };
    let curve_status: std::collections::HashMap<u32, inventia_math::EntityConstraintStatus> = sketch
        .curves
        .iter()
        .enumerate()
        .map(|(idx, cv)| {
            (
                cv.id(),
                cv_status
                    .get(idx)
                    .copied()
                    .unwrap_or(inventia_math::EntityConstraintStatus::UnderConstrained),
            )
        })
        .collect();

    if !sketch.curves.is_empty() {
        for curve in &sketch.curves {
            let reference = sketch.external_bindings.iter().find(|b| b.local_curve_id == Some(curve.id()));
            // A projected datum axis (the sketch's primary axis) is an editing aid only.
            if !is_active
                && reference.is_some_and(|b| b.source.is_datum())
            {
                continue;
            }
            let is_construction = sketch.construction_curves.contains(&curve.id()) || reference.is_some();
            let curve_col = if is_active {
                if overlay.selected_curves.contains(&curve.id()) {
                    [1.0, 0.58, 0.10, 1.0]
                } else if overlay.hovered_sketch_curve == Some(curve.id()) || constraint_hl_curves.contains(&curve.id()) {
                    [0.10, 0.82, 1.0, 1.0]
                } else if let Some(b) = reference {
                    // Projected references: violet (dangling: red), dashed, never constraint-colored.
                    if b.dangling { [0.95, 0.22, 0.22, 0.95] } else { REFERENCE_COLOR }
                } else if is_construction {
                    [0.48, 0.52, 0.62, 0.85]
                } else {
                    match curve_status
                        .get(&curve.id())
                        .copied()
                        .unwrap_or(inventia_math::EntityConstraintStatus::UnderConstrained)
                    {
                        inventia_math::EntityConstraintStatus::UnderConstrained => [0.18, 0.58, 0.98, 1.0],
                        inventia_math::EntityConstraintStatus::FullyConstrained => [0.07, 0.09, 0.12, 1.0],
                        inventia_math::EntityConstraintStatus::OverConstrained => [0.95, 0.22, 0.22, 1.0],
                    }
                }
            } else if overlay.selected_curves.contains(&curve.id()) {
                [1.0, 0.58, 0.10, 1.0]
            } else if overlay.hovered_sketch_curve == Some(curve.id()) {
                [0.10, 0.82, 1.0, 1.0]
            } else if reference.is_some() {
                // Passive sketches: references are internal helpers, keep them faint.
                [0.55, 0.45, 0.75, 0.45]
            } else {
                [0.32, 0.45, 0.62, 0.75]
            };

            let poly = curve.sample_polyline(&sketch.points, 128);
            if is_construction {
                if poly.len() == 2 {
                    push_dashed_line(&mut out.line_verts, frame, lift, poly[0], poly[1], curve.id(), curve_col);
                } else {
                    for (idx, pair) in poly.windows(2).enumerate() {
                        if (idx / 2) % 2 == 0 {
                            let p0 = (frame.to_world(pair[0]) + lift).as_vec3().to_array();
                            let p1 = (frame.to_world(pair[1]) + lift).as_vec3().to_array();
                            push_line(&mut out.line_verts, p0, p1, curve.id(), curve_col);
                        }
                    }
                }
            } else {
                for pair in poly.windows(2) {
                    let p0 = (frame.to_world(pair[0]) + lift).as_vec3().to_array();
                    let p1 = (frame.to_world(pair[1]) + lift).as_vec3().to_array();
                    push_line(&mut out.line_verts, p0, p1, curve.id(), curve_col);
                }
            }

            if is_active
                && let Some(c_idx) = curve.center_idx()
                && c_idx < sketch.points.len()
            {
                let c_uv = sketch.points[c_idx];
                let pt_col = if overlay.selected_points.contains(&c_idx) {
                    [1.0, 0.58, 0.10, 1.0]
                } else if overlay.hovered_sketch_point == Some(c_idx) {
                    [0.10, 0.82, 1.0, 1.0]
                } else {
                    match pt_status
                        .get(c_idx)
                        .copied()
                        .unwrap_or(inventia_math::EntityConstraintStatus::UnderConstrained)
                    {
                        inventia_math::EntityConstraintStatus::UnderConstrained => [0.18, 0.58, 0.98, 1.0],
                        inventia_math::EntityConstraintStatus::FullyConstrained => [0.07, 0.09, 0.12, 1.0],
                        inventia_math::EntityConstraintStatus::OverConstrained => [0.95, 0.22, 0.22, 1.0],
                    }
                };
                append_uv_dot(&mut out.points, frame, c_uv, CENTER_RADIUS_PX, pt_col);
            }
        }
    } else {
        let seg_col = if is_active {
            [0.18, 0.58, 0.98, 1.0]
        } else {
            [0.32, 0.45, 0.62, 0.75]
        };
        for seg in &sketch.segments {
            if seg.start_idx < sketch.points.len() && seg.end_idx < sketch.points.len() {
                let p0 = (frame.to_world(sketch.points[seg.start_idx]) + lift).as_vec3().to_array();
                let p1 = (frame.to_world(sketch.points[seg.end_idx]) + lift).as_vec3().to_array();
                push_line(&mut out.line_verts, p0, p1, 0, seg_col);
            }
        }
    }

    // 3. Vertices & smart dimension lines when active
    if is_active {
        for (i, &uv) in sketch.points.iter().enumerate() {
            let is_user = sketch.user_points.contains(&i);
            // Hover / selection change the color only, never the size.
            let col = if overlay.selected_points.contains(&i) {
                [1.0, 0.58, 0.10, 1.0]
            } else if overlay.hovered_sketch_point == Some(i) || constraint_hl_points.contains(&i) {
                [0.10, 0.82, 1.0, 1.0]
            } else if sketch.is_reference_point(i) {
                REFERENCE_COLOR
            } else {
                match pt_status
                    .get(i)
                    .copied()
                    .unwrap_or(inventia_math::EntityConstraintStatus::UnderConstrained)
                {
                    inventia_math::EntityConstraintStatus::UnderConstrained => {
                        if is_user {
                            [0.20, 0.65, 1.0, 1.0]
                        } else {
                            [0.18, 0.58, 0.98, 1.0]
                        }
                    }
                    inventia_math::EntityConstraintStatus::FullyConstrained => [0.07, 0.09, 0.12, 1.0],
                    inventia_math::EntityConstraintStatus::OverConstrained => [0.95, 0.22, 0.22, 1.0],
                }
            };
            let r = if is_user { USER_POINT_RADIUS_PX } else { POINT_RADIUS_PX };
            append_uv_dot(&mut out.points, frame, uv, r, col);
        }

        append_dimension_witness_lines(out, sketch, frame, lift, overlay);
        append_sketch_constraint_badges(out, sketch, frame, lift, pt_scale, overlay);
    } else {
        for &pt_idx in &sketch.user_points {
            if pt_idx < sketch.points.len() {
                let uv = sketch.points[pt_idx];
                let is_fixed = inventia_protocol::is_point_fixed(pt_idx, &sketch.curves, &sketch.constraints);
                let col = if overlay.selected_points.contains(&pt_idx) {
                    [1.0, 0.58, 0.10, 1.0]
                } else if overlay.hovered_sketch_point == Some(pt_idx) {
                    [0.10, 0.82, 1.0, 1.0]
                } else if is_fixed {
                    [0.12, 0.16, 0.22, 1.0]
                } else {
                    [0.20, 0.65, 1.0, 1.0]
                };
                append_uv_dot(&mut out.points, frame, uv, USER_POINT_RADIUS_PX, col);
            }
        }
    }
}

thread_local! {
    /// Fill triangles of recently drawn regions, by content. The overlay is rebuilt on every
    /// hover change and triangulating is by far its most expensive part.
    static REGION_TRIANGLES: std::cell::RefCell<std::collections::HashMap<u64, (SketchRegion, RegionTriangles)>> = std::cell::RefCell::default();
}

type RegionTriangles = std::rc::Rc<Vec<[DVec2; 3]>>;
/// Regions kept in [`REGION_TRIANGLES`]; past it the cache starts over.
const REGION_CACHE_MAX: usize = 4096;

fn region_triangles(region: &SketchRegion) -> RegionTriangles {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    for loop_pts in std::iter::once(&region.outer_ccw).chain(&region.holes_ccw) {
        loop_pts.len().hash(&mut h);
        for p in loop_pts {
            (p.x.to_bits(), p.y.to_bits()).hash(&mut h);
        }
    }
    let key = h.finish();
    REGION_TRIANGLES.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((r, tris)) = c.get(&key)
            && r == region
        {
            return tris.clone();
        }
        if c.len() >= REGION_CACHE_MAX {
            c.clear();
        }
        let tris = RegionTriangles::new(triangulate_region(region));
        c.insert(key, (region.clone(), tris.clone()));
        tris
    })
}

type SketchStatus = (Vec<inventia_math::EntityConstraintStatus>, Vec<inventia_math::EntityConstraintStatus>);

thread_local! {
    /// Last sketch-status classification keyed by the exact sketch content. The overlay is
    /// rebuilt on every hover change, but the rank-based DOF analysis behind the status
    /// colors (up to ~50 ms on a large sketch) only needs to rerun when the sketch changed.
    static STATUS_CACHE: std::cell::RefCell<Option<(String, SketchStatus)>> = const { std::cell::RefCell::new(None) };
}

fn cached_sketch_status(sketch: &SketchData) -> SketchStatus {
    let key = format!("{:?}|{:?}|{:?}", sketch.points, sketch.curves, sketch.constraints);
    STATUS_CACHE.with(|c| {
        if let Some((k, v)) = c.borrow().as_ref()
            && *k == key
        {
            return v.clone();
        }
        let v = inventia_math::classify_sketch_status(&sketch.points, &sketch.curves, &sketch.constraints);
        *c.borrow_mut() = Some((key, v.clone()));
        v
    })
}

/// Color of projected (external reference) sketch entities.
pub const REFERENCE_COLOR: [f32; 4] = [0.62, 0.38, 0.92, 1.0];

pub fn push_dashed_line(
    lines: &mut Vec<GpuLineVertex>,
    frame: PlaneFrame3,
    lift: DVec3,
    p0: DVec2,
    p1: DVec2,
    id: u32,
    color: [f32; 4],
) {
    let d = p1 - p0;
    let len = d.length();
    if len < 1e-4 {
        return;
    }
    let dir = d / len;
    let dash = 2.5;
    let gap = 1.5;
    let period = dash + gap;
    let mut cur = 0.0;
    while cur < len {
        let seg_end = (cur + dash).min(len);
        let a = p0 + dir * cur;
        let b = p0 + dir * seg_end;
        let w0 = (frame.to_world(a) + lift).as_vec3().to_array();
        let w1 = (frame.to_world(b) + lift).as_vec3().to_array();
        push_line(lines, w0, w1, id, color);
        cur += period;
    }
}

/// Dimension styling, in overlay units (multiply by [`sketch_overlay_pt_scale`] for mm), so
/// arrows, gaps and overshoots keep a constant on-screen size like a technical drawing.
pub const DIM_ARROW_UNITS: f64 = 1.3;
/// Half opening angle of a dimension arrowhead (rad).
pub const DIM_ARROW_HALF_ANGLE_RAD: f64 = 0.33;
/// How far witness (extension) lines run past the dimension line.
pub const DIM_WITNESS_OVERSHOOT_UNITS: f64 = 0.8;
/// Half length of the break in a dimension line where its label sits (the label is plain
/// text that cuts the line in two).
pub const DIM_LABEL_GAP_HALF_UNITS: f64 = 3.0;

/// Draws dimension geometry (sketch `uv` in, world lines out) in one color / entity id.
struct DimPen<'a> {
    lines: &'a mut Vec<GpuLineVertex>,
    frame: PlaneFrame3,
    lift: DVec3,
    id: u32,
    color: [f32; 4],
    /// Overlay unit in mm.
    unit: f64,
}

impl DimPen<'_> {
    fn seg(&mut self, a: DVec2, b: DVec2) {
        if (b - a).length_squared() < 1e-12 {
            return;
        }
        let wa = (self.frame.to_world(a) + self.lift).as_vec3().to_array();
        let wb = (self.frame.to_world(b) + self.lift).as_vec3().to_array();
        push_line(self.lines, wa, wb, self.id, self.color);
    }

    fn arrow_len(&self) -> f64 {
        DIM_ARROW_UNITS * self.unit
    }

    fn gap_half(&self) -> f64 {
        DIM_LABEL_GAP_HALF_UNITS * self.unit
    }

    /// Open arrowhead with its tip at `tip`, pointing along `dir`.
    fn arrow(&mut self, tip: DVec2, dir: DVec2) {
        let d = dir.normalize_or_zero();
        if d == DVec2::ZERO {
            return;
        }
        let back = -d * self.arrow_len();
        let (s, c) = DIM_ARROW_HALF_ANGLE_RAD.sin_cos();
        let w0 = DVec2::new(back.x * c - back.y * s, back.x * s + back.y * c);
        let w1 = DVec2::new(back.x * c + back.y * s, -back.x * s + back.y * c);
        self.seg(tip, tip + w0);
        self.seg(tip, tip + w1);
    }

    /// Witness (extension) line from the measured geometry point `from` to the dimension line
    /// at `to`, running a little past it.
    fn witness(&mut self, from: DVec2, to: DVec2) {
        let d = to - from;
        let len = d.length();
        if len < 1e-6 {
            return;
        }
        self.seg(from, to + d / len * DIM_WITNESS_OVERSHOOT_UNITS * self.unit);
    }

    /// Straight run from `a` to `b` broken around the projection of `label` (when it falls on
    /// the run), extended to reach the label when the label sits outside `a..b`.
    fn run_with_gap(&mut self, a: DVec2, b: DVec2, label: DVec2, extra_lo: f64, extra_hi: f64) {
        let d = b - a;
        let len = d.length();
        if len < 1e-9 {
            return;
        }
        let u = d / len;
        let g = self.gap_half();
        let t = (label - a).dot(u);
        let t_min = (-extra_lo).min(t - g);
        let t_max = (len + extra_hi).max(t + g);
        if g <= 0.0 {
            self.seg(a + u * t_min, a + u * t_max);
            return;
        }
        if t - g > t_min {
            self.seg(a + u * t_min, a + u * (t - g));
        }
        if t_max > t + g {
            self.seg(a + u * (t + g), a + u * t_max);
        }
    }

    /// Dimension line between `a` and `b` with arrowheads on both ends (inside pointing out,
    /// or outside pointing in when the span is too short), broken at the label.
    fn dim_line(&mut self, a: DVec2, b: DVec2, label: DVec2) {
        let d = b - a;
        let len = d.length();
        if len < 1e-9 {
            return;
        }
        let u = d / len;
        let arrow = self.arrow_len();
        if len >= 2.5 * arrow {
            self.run_with_gap(a, b, label, 0.0, 0.0);
            self.arrow(a, -u);
            self.arrow(b, u);
        } else {
            self.run_with_gap(a, b, label, 2.0 * arrow, 2.0 * arrow);
            self.arrow(a, u);
            self.arrow(b, -u);
        }
    }

    /// Two-witness linear dimension measuring `p0`..`p1` along the unit direction `u`; the
    /// dimension line passes through `label`.
    fn linear(&mut self, p0: DVec2, p1: DVec2, u: DVec2, label: DVec2) {
        let n = DVec2::new(-u.y, u.x);
        let e0 = p0 + n * (label - p0).dot(n);
        let e1 = p1 + n * (label - p1).dot(n);
        self.witness(p0, e0);
        self.witness(p1, e1);
        self.dim_line(e0, e1, label);
    }

    /// Arc of radius `r` around `c` from angle `a0` sweeping `sweep` (rad), broken around
    /// the label angle `a_label` when it lies on the arc.
    fn arc_with_gap(&mut self, c: DVec2, r: f64, a0: f64, sweep: f64, a_label: f64) {
        let mut rel = a_label - a0;
        if sweep >= 0.0 {
            rel = rel.rem_euclid(std::f64::consts::TAU);
        } else {
            rel = -(-rel).rem_euclid(std::f64::consts::TAU);
        }
        let f_label = if sweep.abs() > 1e-9 { rel / sweep } else { -1.0 };
        let df = if sweep.abs() > 1e-9 { self.gap_half() / (r * sweep.abs()) } else { 0.0 };
        let pieces: Vec<(f64, f64)> = if df > 0.0 && (0.0..=1.0).contains(&f_label) {
            vec![(0.0, f_label - df), (f_label + df, 1.0)]
        } else {
            vec![(0.0, 1.0)]
        };
        for (f0, f1) in pieces {
            if f1 <= f0 {
                continue;
            }
            let segs = ((48.0 * (f1 - f0)).ceil() as usize).max(2);
            let at = |f: f64| {
                let ang = a0 + sweep * f;
                c + DVec2::new(ang.cos(), ang.sin()) * r
            };
            for i in 0..segs {
                let fa = f0 + (f1 - f0) * i as f64 / segs as f64;
                let fb = f0 + (f1 - f0) * (i + 1) as f64 / segs as f64;
                self.seg(at(fa), at(fb));
            }
        }
    }

    /// Radius / diameter of the circle (`c`, `r`), technical-drawing style:
    /// label outside the circle -> leader from the label with an arrow onto the rim;
    /// label inside -> radius line from the center (one arrow) or a diameter chord through the
    /// center (two arrows), broken at the label.
    fn radial(&mut self, c: DVec2, r: f64, label: DVec2, diameter: bool) {
        let v = label - c;
        let dist = v.length();
        if dist < 1e-6 || r <= 0.0 {
            return;
        }
        let dir = v / dist;
        let rim = c + dir * r;
        if dist > r {
            let start = if dist - self.gap_half() > r { label - dir * self.gap_half() } else { label };
            self.seg(start, rim);
            self.arrow(rim, -dir);
        } else if diameter {
            self.dim_line(c - dir * r, rim, label);
        } else {
            self.run_with_gap(c, rim, label, 0.0, 0.0);
            self.arrow(rim, dir);
        }
    }
}

pub fn append_dimension_witness_lines(
    out: &mut BuiltGpuGeometry,
    sketch: &SketchData,
    frame: PlaneFrame3,
    lift: DVec3,
    overlay: &SketchOverlayInput<'_>,
) {
    let unit = sketch_overlay_pt_scale(overlay_camera_distance(overlay));
    for (c_idx, constraint) in sketch.constraints.iter().enumerate() {
        let SketchConstraint::Dimension { id, kind, label_pos_uv, driven, .. } = *constraint else {
            continue;
        };

        // Dimension Color Priority:
        // Selected: vibrant orange
        // Hovered: bright cyan
        // Driven: cool reference silver-gray
        // Driving: crisp gold-amber
        let dim_col = if overlay.selected_constraint_indices.contains(&c_idx) {
            [1.0, 0.58, 0.10, 1.0]
        } else if overlay.hovered_constraint_idx == Some(c_idx) {
            [0.12, 0.85, 1.0, 1.0]
        } else if driven {
            [0.58, 0.64, 0.72, 0.90]
        } else {
            [0.96, 0.78, 0.22, 0.95]
        };
        let mut pen = DimPen { lines: &mut out.line_verts, frame, lift, id, color: dim_col, unit };
        let label = label_pos_uv;
        let pts = &sketch.points;

        match kind {
            DimensionKind::Horizontal { p0, p1 } => {
                if p0 < pts.len() && p1 < pts.len() {
                    pen.linear(pts[p0], pts[p1], DVec2::X, label);
                }
            }
            DimensionKind::Vertical { p0, p1 } => {
                if p0 < pts.len() && p1 < pts.len() {
                    pen.linear(pts[p0], pts[p1], DVec2::Y, label);
                }
            }
            DimensionKind::Direct { p0, p1 } => {
                if p0 < pts.len() && p1 < pts.len() {
                    let d = pts[p1] - pts[p0];
                    if d.length() >= 1e-6 {
                        pen.linear(pts[p0], pts[p1], d.normalize(), label);
                    }
                }
            }
            DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
                let Some(curve) = sketch.curves.iter().find(|c| c.id() == curve_id) else {
                    continue;
                };
                let Some(c_idx) = curve.center_idx() else {
                    continue;
                };
                if c_idx >= pts.len() {
                    continue;
                }
                let r = curve.radius(pts).unwrap_or(0.0);
                pen.radial(pts[c_idx], r, label, matches!(kind, DimensionKind::Diameter { .. }));
            }
            DimensionKind::LineLineDistance { line_a, line_b } => {
                let ca = sketch.curves.iter().find(|c| c.id() == line_a);
                let cb = sketch.curves.iter().find(|c| c.id() == line_b);
                if let (
                    Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                    Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                ) = (ca.copied(), cb.copied())
                    && sa < pts.len()
                    && ea < pts.len()
                    && sb < pts.len()
                    && eb < pts.len()
                {
                    let (start_a, end_a, start_b, end_b) = (pts[sa], pts[ea], pts[sb], pts[eb]);
                    let va = end_a - start_a;
                    let len_a = va.length();
                    if len_a < 1e-9 {
                        continue;
                    }
                    let t_a = va / len_a;
                    let n_a = DVec2::new(-t_a.y, t_a.x);

                    let s_a = (label - start_a).dot(t_a);
                    let p_a = start_a + t_a * s_a;
                    let mid_b = (start_b + end_b) * 0.5;
                    let d_ab = (mid_b - start_a).dot(n_a);
                    let p_b = p_a + n_a * d_ab;

                    // Witness extensions on lines A and B when the dimension sits past their ends.
                    if s_a < 0.0 {
                        pen.witness(start_a, p_a);
                    } else if s_a > len_a {
                        pen.witness(end_a, p_a);
                    }
                    let vb = end_b - start_b;
                    let len_b = vb.length();
                    if len_b >= 1e-9 {
                        let t_b = vb / len_b;
                        let s_b = (p_b - start_b).dot(t_b);
                        if s_b < 0.0 {
                            pen.witness(start_b, p_b);
                        } else if s_b > len_b {
                            pen.witness(end_b, p_b);
                        }
                    }
                    pen.dim_line(p_a, p_b, label);
                }
            }
            DimensionKind::LinePointDistance { line_id, pt_idx } => {
                if pt_idx < pts.len()
                    && let Some(SketchCurve::Line { start_idx, end_idx, .. }) = sketch.curves.iter().find(|c| c.id() == line_id)
                    && *start_idx < pts.len()
                    && *end_idx < pts.len()
                {
                    let (pt, p0, p1) = (pts[pt_idx], pts[*start_idx], pts[*end_idx]);
                    let v = p1 - p0;
                    let len = v.length();
                    if len >= 1e-9 {
                        let t = v / len;
                        let s_pt = (pt - p0).dot(t);
                        let p_proj = p0 + t * s_pt;
                        let offset_t = (label - p_proj).dot(t);
                        let p_line = p_proj + t * offset_t;
                        let p_target = pt + t * offset_t;

                        pen.witness(pt, p_target);
                        let s_line = s_pt + offset_t;
                        if s_line < 0.0 {
                            pen.witness(p0, p_line);
                        } else if s_line > len {
                            pen.witness(p1, p_line);
                        }
                        pen.dim_line(p_line, p_target, label);
                    }
                }
            }
            DimensionKind::Angle { line_a, line_b } => {
                let ca = sketch.curves.iter().find(|c| c.id() == line_a);
                let cb = sketch.curves.iter().find(|c| c.id() == line_b);
                if let (
                    Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                    Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                ) = (ca.copied(), cb.copied())
                    && sa < pts.len()
                    && ea < pts.len()
                    && sb < pts.len()
                    && eb < pts.len()
                {
                    let (a0, a1) = (pts[sa], pts[ea]);
                    let (b0, b1) = (pts[sb], pts[eb]);
                    let va = a1 - a0;
                    let vb = b1 - b0;
                    let denom = va.perp_dot(vb);
                    let len_a = va.length();
                    let len_b = vb.length();
                    if denom.abs() >= 1e-9 && len_a >= 1e-9 && len_b >= 1e-9 {
                        let t = (b0 - a0).perp_dot(vb) / denom;
                        let p_int = a0 + va * t;
                        let v_lab = label - p_int;
                        let r_arc = v_lab.length().clamp(6.0, 200.0);

                        let sgn_a = if v_lab.dot(va) >= 0.0 { 1.0 } else { -1.0 };
                        let sgn_b = if v_lab.dot(vb) >= 0.0 { 1.0 } else { -1.0 };
                        let ray_a = sgn_a * (va / len_a);
                        let ray_b = sgn_b * (vb / len_b);

                        let ang_a = ray_a.y.atan2(ray_a.x);
                        let ang_b = ray_b.y.atan2(ray_b.x);
                        let mut diff = ang_b - ang_a;
                        while diff <= -std::f64::consts::PI {
                            diff += 2.0 * std::f64::consts::PI;
                        }
                        while diff > std::f64::consts::PI {
                            diff -= 2.0 * std::f64::consts::PI;
                        }

                        pen.arc_with_gap(p_int, r_arc, ang_a, diff, v_lab.y.atan2(v_lab.x));
                        // Arrowheads tangent to the arc, pointing out of it at both ends.
                        let tangent = |ang: f64| DVec2::new(-ang.sin(), ang.cos()) * diff.signum();
                        let ang_end = ang_a + diff;
                        pen.arrow(p_int + DVec2::new(ang_a.cos(), ang_a.sin()) * r_arc, -tangent(ang_a));
                        pen.arrow(p_int + DVec2::new(ang_end.cos(), ang_end.sin()) * r_arc, tangent(ang_end));

                        // Witness extensions along each line up to the arc.
                        for (ray, q0, q1) in [(ray_a, a0, a1), (ray_b, b0, b1)] {
                            let d0 = (q0 - p_int).dot(ray);
                            let d1 = (q1 - p_int).dot(ray);
                            let (lo, hi) = (d0.min(d1), d0.max(d1));
                            if r_arc > hi {
                                pen.witness(p_int + ray * hi, p_int + ray * r_arc);
                            } else if r_arc < lo && lo > 0.0 {
                                pen.witness(p_int + ray * lo, p_int + ray * r_arc);
                            }
                        }
                    }
                }
            }
            DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
                let circle_curve = sketch.curves.iter().find(|c| c.id() == circle_id);
                let line_curve = sketch.curves.iter().find(|c| c.id() == line_id);
                if let (Some(curve), Some(SketchCurve::Line { start_idx: sl, end_idx: el, .. })) = (circle_curve, line_curve)
                    && let Some(c_idx) = curve.center_idx()
                    && c_idx < pts.len()
                    && *sl < pts.len()
                    && *el < pts.len()
                {
                    let c = pts[c_idx];
                    let r = curve.radius(pts).unwrap_or(0.0);
                    let (l0, l1) = (pts[*sl], pts[*el]);
                    let vl = l1 - l0;
                    let len = vl.length();
                    if len >= 1e-9 {
                        let t = vl / len;
                        let s_c = (c - l0).dot(t);
                        let p_proj_c = l0 + t * s_c;
                        let diff_c = c - p_proj_c;
                        let dist_c = diff_c.length();
                        let n = if dist_c >= 1e-6 { diff_c / dist_c } else { DVec2::new(-t.y, t.x) };

                        let anchor_c = match circle_anchor {
                            1 => c - n * r,
                            2 => c + n * r,
                            _ => c,
                        };
                        let s_anchor = (anchor_c - l0).dot(t);
                        let p_proj = l0 + t * s_anchor;
                        let offset_t = (label - p_proj).dot(t);
                        let p_line = p_proj + t * offset_t;
                        let p_target = anchor_c + t * offset_t;

                        pen.witness(anchor_c, p_target);
                        let s_line = s_anchor + offset_t;
                        if s_line < 0.0 {
                            pen.witness(l0, p_line);
                        } else if s_line > len {
                            pen.witness(l1, p_line);
                        }
                        pen.dim_line(p_line, p_target, label);
                    }
                }
            }
            DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
                if let Some(curve) = sketch.curves.iter().find(|c| c.id() == circle_id)
                    && let Some(c_idx) = curve.center_idx()
                    && c_idx < pts.len()
                    && pt_idx < pts.len()
                {
                    let c = pts[c_idx];
                    let r = curve.radius(pts).unwrap_or(0.0);
                    let pt = pts[pt_idx];
                    let diff = pt - c;
                    let u = if diff.length() >= 1e-6 { diff.normalize() } else { DVec2::X };
                    let anchor_c = match circle_anchor {
                        1 => c + u * r,
                        2 => c - u * r,
                        _ => c,
                    };
                    let d_vec = pt - anchor_c;
                    if d_vec.length() >= 1e-6 {
                        pen.linear(anchor_c, pt, d_vec.normalize(), label);
                    }
                }
            }
            DimensionKind::CircleCircleDistance { circle_a, circle_b, anchor_a, anchor_b } => {
                let ca_opt = sketch.curves.iter().find(|c| c.id() == circle_a);
                let cb_opt = sketch.curves.iter().find(|c| c.id() == circle_b);
                if let (Some(ca_curve), Some(cb_curve)) = (ca_opt, cb_opt)
                    && let (Some(ca_idx), Some(cb_idx)) = (ca_curve.center_idx(), cb_curve.center_idx())
                    && ca_idx < pts.len()
                    && cb_idx < pts.len()
                {
                    let (ca, cb) = (pts[ca_idx], pts[cb_idx]);
                    let ra = ca_curve.radius(pts).unwrap_or(0.0);
                    let rb = cb_curve.radius(pts).unwrap_or(0.0);
                    let diff = cb - ca;
                    let u = if diff.length() >= 1e-6 { diff.normalize() } else { DVec2::X };
                    let anchor_a_pt = match anchor_a {
                        1 => ca + u * ra,
                        2 => ca - u * ra,
                        _ => ca,
                    };
                    let anchor_b_pt = match anchor_b {
                        1 => cb - u * rb,
                        2 => cb + u * rb,
                        _ => cb,
                    };
                    let d_vec = anchor_b_pt - anchor_a_pt;
                    if d_vec.length() >= 1e-6 {
                        pen.linear(anchor_a_pt, anchor_b_pt, d_vec.normalize(), label);
                    }
                }
            }
        }
    }
}

pub fn append_active_sketch_grid(lines: &mut Vec<GpuLineVertex>, frame: PlaneFrame3) {
    let lift = frame.normal * 0.01;
    let axis_u = [0.22, 0.78, 0.38, 0.65]; // subtle green
    let axis_v = [0.88, 0.30, 0.30, 0.65]; // subtle coral-red
    push_dashed_line(lines, frame, lift, DVec2::new(-120.0, 0.0), DVec2::new(120.0, 0.0), 0, axis_u);
    push_dashed_line(lines, frame, lift, DVec2::new(0.0, -120.0), DVec2::new(0.0, 120.0), 0, axis_v);
}

/// Radius of a sketch end point dot (physical px, constant at any zoom).
pub const POINT_RADIUS_PX: f32 = 3.5;
/// Radius of a user (standalone) sketch point dot.
pub const USER_POINT_RADIUS_PX: f32 = 4.0;
/// Radius of an arc / circle center dot.
pub const CENTER_RADIUS_PX: f32 = 3.0;

/// Screen-space dot (constant pixel size, filled with a thin dark outline) at a sketch point.
pub fn append_uv_dot(points: &mut Vec<GpuPointSprite>, frame: PlaneFrame3, center_uv: DVec2, radius_px: f32, color: [f32; 4]) {
    let p = (frame.to_world(center_uv) + frame.normal * 0.012).as_vec3().to_array();
    points.push(crate::scene_builder::point_sprite(p, radius_px, color));
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum EntityKey {
    Point(usize),
    Curve(u32),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BadgeGlyph {
    Horizontal,
    Vertical,
    Parallel,
    Tangent,
    Equal,
    Concentric,
    Midpoint,
    Coincident,
    Symmetric,
    Fix,
}

/// Camera distance (mm) the overlay is built for.
fn overlay_camera_distance(overlay: &SketchOverlayInput<'_>) -> f64 {
    if overlay.camera_distance_mm > 0.0 {
        overlay.camera_distance_mm as f64
    } else if let Some((_, scale, _)) = overlay.gizmo_state {
        (scale * 4.5) as f64
    } else {
        180.0
    }
}

/// Overlay scale unit (mm per "point unit") used for every fixed-screen-size sketch decoration.
/// One unit is roughly 6-7 px on a typical viewport, independent of zoom. The client's badge
/// hit-testing must use the exact same value.
pub fn sketch_overlay_pt_scale(camera_distance_mm: f64) -> f64 {
    (camera_distance_mm.max(1.0) / 180.0).clamp(0.015, 8.0)
}

/// Badge half-size, offset of the first badge from its host entity, and stacking pitch, all in
/// overlay units (multiply by `pt_scale` for mm).
pub const BADGE_HALF_UNITS: f64 = 0.85;
pub const BADGE_OFFSET_UNITS: f64 = 1.9;
pub const BADGE_PITCH_UNITS: f64 = 2.0;

pub fn get_entity_anchor(entity: EntityKey, sketch: &SketchData) -> Option<DVec2> {
    match entity {
        EntityKey::Point(pid) => sketch.points.get(pid).copied(),
        EntityKey::Curve(cid) => {
            let cv = sketch.curves.iter().find(|c| c.id() == cid)?;
            match *cv {
                SketchCurve::Line { start_idx, end_idx, .. } => {
                    if start_idx < sketch.points.len() && end_idx < sketch.points.len() {
                        Some(0.5 * (sketch.points[start_idx] + sketch.points[end_idx]))
                    } else {
                        None
                    }
                }
                SketchCurve::Circle { center_idx, radius_mm, .. } => {
                    if center_idx < sketch.points.len() {
                        Some(sketch.points[center_idx] + DVec2::new(radius_mm * 0.707, radius_mm * 0.707))
                    } else {
                        None
                    }
                }
                SketchCurve::Arc { .. } | SketchCurve::Spline { .. } => {
                    let poly = cv.sample_polyline(&sketch.points, 16);
                    if !poly.is_empty() {
                        Some(poly[poly.len() / 2])
                    } else {
                        None
                    }
                }
            }
        }
    }
}

/// Line whose two endpoints are exactly `p0`/`p1` (used to attach H/V badges to the line).
fn line_between(sketch: &SketchData, p0: usize, p1: usize) -> Option<u32> {
    sketch.curves.iter().find_map(|cv| match *cv {
        SketchCurve::Line { id, start_idx, end_idx }
            if (start_idx == p0 && end_idx == p1) || (start_idx == p1 && end_idx == p0) =>
        {
            Some(id)
        }
        _ => None,
    })
}

/// Glyph of a geometric constraint (`None` for dimensions, which have their own labels).
pub fn constraint_glyph(c: &SketchConstraint) -> Option<BadgeGlyph> {
    Some(match c {
        SketchConstraint::Horizontal { .. } => BadgeGlyph::Horizontal,
        SketchConstraint::Vertical { .. } => BadgeGlyph::Vertical,
        SketchConstraint::Parallel { .. } => BadgeGlyph::Parallel,
        SketchConstraint::Tangent { .. } => BadgeGlyph::Tangent,
        SketchConstraint::Equal { .. } => BadgeGlyph::Equal,
        SketchConstraint::Concentric { .. } => BadgeGlyph::Concentric,
        SketchConstraint::Midpoint { .. } => BadgeGlyph::Midpoint,
        SketchConstraint::Coincident { .. } | SketchConstraint::PointOnCurve { .. } => BadgeGlyph::Coincident,
        SketchConstraint::Symmetric { .. } => BadgeGlyph::Symmetric,
        SketchConstraint::FixPoint { .. } | SketchConstraint::FixCurve { .. } => BadgeGlyph::Fix,
        SketchConstraint::Dimension { .. } => return None,
    })
}

/// Human-readable constraint name for tooltips.
pub fn constraint_display_name(c: &SketchConstraint) -> &'static str {
    match c {
        SketchConstraint::Horizontal { .. } => "Horizontal",
        SketchConstraint::Vertical { .. } => "Vertical",
        SketchConstraint::Parallel { .. } => "Parallel",
        SketchConstraint::Tangent { .. } => "Tangent",
        SketchConstraint::Equal { .. } => "Equal",
        SketchConstraint::Concentric { .. } => "Concentric",
        SketchConstraint::Midpoint { .. } => "Midpoint",
        SketchConstraint::Coincident { .. } => "Coincident",
        SketchConstraint::PointOnCurve { .. } => "Coincident (point on curve)",
        SketchConstraint::Symmetric { .. } => "Symmetric",
        SketchConstraint::FixPoint { .. } | SketchConstraint::FixCurve { .. } => "Fix",
        SketchConstraint::Dimension { .. } => "Dimension",
    }
}

/// Every sketch entity a constraint acts on (for hover highlighting / visibility).
pub fn constraint_target_entities(c: &SketchConstraint, sketch: &SketchData) -> Vec<EntityKey> {
    match *c {
        SketchConstraint::Horizontal { p0, p1 } | SketchConstraint::Vertical { p0, p1 } => match line_between(sketch, p0, p1) {
            Some(lid) => vec![EntityKey::Curve(lid), EntityKey::Point(p0), EntityKey::Point(p1)],
            None => vec![EntityKey::Point(p0), EntityKey::Point(p1)],
        },
        SketchConstraint::Parallel { curve_a, curve_b }
        | SketchConstraint::Tangent { curve_a, curve_b }
        | SketchConstraint::Equal { curve_a, curve_b }
        | SketchConstraint::Concentric { curve_a, curve_b } => vec![EntityKey::Curve(curve_a), EntityKey::Curve(curve_b)],
        SketchConstraint::Midpoint { pt_idx, curve_id } | SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
            vec![EntityKey::Point(pt_idx), EntityKey::Curve(curve_id)]
        }
        SketchConstraint::Coincident { p0, p1 } => vec![EntityKey::Point(p0), EntityKey::Point(p1)],
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
            vec![EntityKey::Point(p0), EntityKey::Point(p1), EntityKey::Curve(axis_curve_id)]
        }
        SketchConstraint::FixPoint { pt_idx, .. } => vec![EntityKey::Point(pt_idx)],
        SketchConstraint::FixCurve { curve_id } => vec![EntityKey::Curve(curve_id)],
        SketchConstraint::Dimension { .. } => Vec::new(),
    }
}

/// Entities that carry a badge for this constraint (one badge per host; two-curve relations
/// show a badge on each curve so either can be hovered).
fn constraint_badge_hosts(c: &SketchConstraint, sketch: &SketchData) -> Vec<EntityKey> {
    match *c {
        SketchConstraint::Horizontal { p0, p1 } | SketchConstraint::Vertical { p0, p1 } => match line_between(sketch, p0, p1) {
            Some(lid) => vec![EntityKey::Curve(lid)],
            None => vec![EntityKey::Point(p1)],
        },
        SketchConstraint::Parallel { curve_a, curve_b }
        | SketchConstraint::Tangent { curve_a, curve_b }
        | SketchConstraint::Equal { curve_a, curve_b }
        | SketchConstraint::Concentric { curve_a, curve_b } => {
            if curve_a == curve_b {
                vec![EntityKey::Curve(curve_a)]
            } else {
                vec![EntityKey::Curve(curve_a), EntityKey::Curve(curve_b)]
            }
        }
        SketchConstraint::Midpoint { pt_idx, .. } | SketchConstraint::PointOnCurve { pt_idx, .. } => {
            vec![EntityKey::Point(pt_idx)]
        }
        SketchConstraint::Coincident { p0, .. } => vec![EntityKey::Point(p0)],
        SketchConstraint::Symmetric { axis_curve_id, .. } => vec![EntityKey::Curve(axis_curve_id)],
        SketchConstraint::FixPoint { pt_idx, .. } => vec![EntityKey::Point(pt_idx)],
        SketchConstraint::FixCurve { curve_id } => vec![EntityKey::Curve(curve_id)],
        SketchConstraint::Dimension { .. } => Vec::new(),
    }
}

/// Anchor point on the host plus the outward offset direction and the stacking direction.
fn host_frame(host: EntityKey, sketch: &SketchData) -> Option<(DVec2, DVec2, DVec2)> {
    match host {
        EntityKey::Point(pid) => {
            let p = *sketch.points.get(pid)?;
            Some((p, DVec2::new(std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2), DVec2::X))
        }
        EntityKey::Curve(cid) => {
            let cv = sketch.curves.iter().find(|c| c.id() == cid)?;
            match *cv {
                SketchCurve::Line { start_idx, end_idx, .. } => {
                    let (a, b) = (*sketch.points.get(start_idx)?, *sketch.points.get(end_idx)?);
                    let d = b - a;
                    let dir = if d.length_squared() > 1e-18 { d.normalize() } else { DVec2::X };
                    // Consistent side: the normal pointing "up" (or left for vertical lines).
                    let mut n = DVec2::new(-dir.y, dir.x);
                    if n.y < -1e-9 || (n.y.abs() <= 1e-9 && n.x > 0.0) {
                        n = -n;
                    }
                    let along = if dir.x < -1e-9 || (dir.x.abs() <= 1e-9 && dir.y < 0.0) { -dir } else { dir };
                    Some((0.5 * (a + b), n, along))
                }
                SketchCurve::Circle { center_idx, radius_mm, .. } => {
                    let c = *sketch.points.get(center_idx)?;
                    let n = DVec2::new(std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::FRAC_1_SQRT_2);
                    Some((c + n * radius_mm, n, DVec2::new(std::f64::consts::FRAC_1_SQRT_2, -std::f64::consts::FRAC_1_SQRT_2)))
                }
                SketchCurve::Spline { .. } => {
                    let b = cv.bezier(&sketch.points)?;
                    let along = (inventia_math::bezier_at(&b, 0.51) - inventia_math::bezier_at(&b, 0.49)).try_normalize().unwrap_or(DVec2::X);
                    let along = if along.x < 0.0 { -along } else { along };
                    Some((inventia_math::bezier_at(&b, 0.5), along.perp(), along))
                }
                SketchCurve::Arc { center_idx, .. } => {
                    let c = *sketch.points.get(center_idx)?;
                    let poly = cv.sample_polyline(&sketch.points, 16);
                    let mid = *poly.get(poly.len() / 2)?;
                    let r = mid - c;
                    let n = if r.length_squared() > 1e-18 { r.normalize() } else { DVec2::Y };
                    Some((mid, n, DVec2::new(n.y, -n.x)))
                }
            }
        }
    }
}

/// Screen-fixed-size badge placed next to its host entity.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BadgeLayout {
    pub constraint_idx: usize,
    pub host: EntityKey,
    pub center: DVec2,
    pub glyph: BadgeGlyph,
    /// Half edge length of the square badge in mm.
    pub half_size_mm: f64,
}

/// Lays out constraint badges: each badge sits offset from its host entity (so it never covers
/// the geometry) and badges sharing a host are stacked side by side. `include(ci)` selects which
/// constraints get badges; stacking slots are assigned only among included ones so the layout
/// matches what is drawn.
pub fn layout_constraint_badges(
    sketch: &SketchData,
    pt_scale: f64,
    mut include: impl FnMut(usize, &SketchConstraint) -> bool,
) -> Vec<BadgeLayout> {
    let mut per_host: Vec<(EntityKey, Vec<(usize, BadgeGlyph)>)> = Vec::new();
    for (ci, c) in sketch.constraints.iter().enumerate() {
        let Some(glyph) = constraint_glyph(c) else { continue };
        let reference_lock = match *c {
            SketchConstraint::FixCurve { curve_id } => sketch.is_reference_curve(curve_id),
            SketchConstraint::FixPoint { pt_idx, .. } => sketch.is_reference_point(pt_idx),
            _ => false,
        };
        if reference_lock || !include(ci, c) {
            continue;
        }
        for host in constraint_badge_hosts(c, sketch) {
            match per_host.iter_mut().find(|(h, _)| *h == host) {
                Some((_, v)) => v.push((ci, glyph)),
                None => per_host.push((host, vec![(ci, glyph)])),
            }
        }
    }
    let half = BADGE_HALF_UNITS * pt_scale;
    let offset = BADGE_OFFSET_UNITS * pt_scale;
    let pitch = BADGE_PITCH_UNITS * pt_scale;
    let mut out = Vec::new();
    for (host, badges) in per_host {
        let Some((anchor, normal, along)) = host_frame(host, sketch) else { continue };
        let count = badges.len() as f64;
        for (k, (ci, glyph)) in badges.into_iter().enumerate() {
            let shift = (k as f64 - 0.5 * (count - 1.0)) * pitch;
            let center = match host {
                // Point hosts stack to the right of the first diagonal slot.
                EntityKey::Point(_) => anchor + normal * offset + along * (k as f64 * pitch),
                EntityKey::Curve(_) => anchor + normal * offset + along * shift,
            };
            if center.is_finite() {
                out.push(BadgeLayout { constraint_idx: ci, host, center, glyph, half_size_mm: half });
            }
        }
    }
    out
}

/// Which constraints show badges for a given hover/selection state (shared by renderer and
/// client hit-testing so hover targets always match what is drawn).
#[derive(Clone, Copy, Debug, Default)]
pub struct BadgeVisibility<'a> {
    pub show_all: bool,
    pub hovered_curve: Option<u32>,
    pub hovered_point: Option<usize>,
    pub selected_curves: &'a [u32],
    pub selected_points: &'a [usize],
    pub hovered_constraint: Option<usize>,
    pub selected_constraints: &'a [usize],
}

impl BadgeVisibility<'_> {
    pub fn includes(&self, ci: usize, c: &SketchConstraint, sketch: &SketchData) -> bool {
        if self.show_all || self.hovered_constraint == Some(ci) || self.selected_constraints.contains(&ci) {
            return true;
        }
        constraint_target_entities(c, sketch).iter().any(|e| match *e {
            EntityKey::Point(p) => self.hovered_point == Some(p) || self.selected_points.contains(&p),
            EntityKey::Curve(cid) => self.hovered_curve == Some(cid) || self.selected_curves.contains(&cid),
        })
    }
}

/// Pixel-exact (well, `pt_scale`-exact) badge hit test among the badges `vis` makes visible.
/// Returns the constraint index of the badge closest to the cursor.
pub fn pick_visible_constraint_badge(
    sketch: &SketchData,
    cursor_uv: DVec2,
    pt_scale: f64,
    vis: &BadgeVisibility<'_>,
) -> Option<usize> {
    layout_constraint_badges(sketch, pt_scale, |ci, c| vis.includes(ci, c, sketch))
        .into_iter()
        .filter(|b| {
            let d = cursor_uv - b.center;
            let r = b.half_size_mm * 1.15;
            d.x.abs() <= r && d.y.abs() <= r
        })
        .min_by(|a, b| (cursor_uv - a.center).length().total_cmp(&(cursor_uv - b.center).length()))
        .map(|b| b.constraint_idx)
}

/// Legacy entry point: badge anchor (first host's anchor) and glyph of a constraint.
pub fn constraint_badge_anchor_and_glyph(c: &SketchConstraint, sketch: &SketchData) -> Option<(DVec2, BadgeGlyph)> {
    let glyph = constraint_glyph(c)?;
    let host = *constraint_badge_hosts(c, sketch).first()?;
    get_entity_anchor(host, sketch).map(|a| (a, glyph))
}

pub fn append_sketch_constraint_badges(
    out: &mut BuiltGpuGeometry,
    sketch: &SketchData,
    frame: PlaneFrame3,
    lift: DVec3,
    pt_scale: f64,
    overlay: &SketchOverlayInput<'_>,
) {
    let vis = BadgeVisibility {
        show_all: overlay.show_all_sketch_constraints,
        hovered_curve: overlay.hovered_sketch_curve_id.or(overlay.hovered_sketch_curve),
        hovered_point: overlay.hovered_sketch_point_idx.or(overlay.hovered_sketch_point),
        selected_curves: overlay.selected_curves,
        selected_points: overlay.selected_points,
        hovered_constraint: overlay.hovered_constraint_idx,
        selected_constraints: overlay.selected_constraint_indices,
    };
    for b in layout_constraint_badges(sketch, pt_scale, |ci, c| vis.includes(ci, c, sketch)) {
        let state = if overlay.selected_constraint_indices.contains(&b.constraint_idx) {
            BadgeState::Selected
        } else if overlay.hovered_constraint_idx == Some(b.constraint_idx) {
            BadgeState::Hovered
        } else {
            BadgeState::Normal
        };
        append_constraint_badge(&mut out.line_verts, frame, lift, b.center, b.glyph, b.half_size_mm, state);
    }
}

/// Picks among ALL glyph badges (as laid out with every constraint visible).
pub fn pick_sketch_constraint_badge(sketch: &SketchData, cursor_uv: DVec2, pt_scale: f64) -> Option<usize> {
    let vis = BadgeVisibility { show_all: true, ..Default::default() };
    pick_visible_constraint_badge(sketch, cursor_uv, pt_scale, &vis)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum BadgeState {
    Normal,
    Hovered,
    Selected,
}

fn append_constraint_badge(
    lines: &mut Vec<GpuLineVertex>,
    frame: PlaneFrame3,
    lift: DVec3,
    center_uv: DVec2,
    glyph: BadgeGlyph,
    half_size_mm: f64,
    state: BadgeState,
) {
    // Glyph geometry is expressed in units of half the badge half-size.
    let pt_scale = 0.5 * half_size_mm;
    let hw = half_size_mm;
    let hh = half_size_mm;
    let box_col = match state {
        BadgeState::Normal => [0.22, 0.28, 0.38, 0.90],
        BadgeState::Hovered => [0.10, 0.82, 1.0, 1.0],
        BadgeState::Selected => [1.0, 0.58, 0.10, 1.0],
    };
    let glyph_col = [0.95, 0.98, 1.0, 1.0];
    // Badges sit slightly above the sketch geometry so they stay readable.
    let lift = lift * 1.5;

    // Badge box
    let p_min = center_uv - DVec2::new(hw, hh);
    let p_max = center_uv + DVec2::new(hw, hh);
    let c0 = DVec2::new(p_min.x, p_min.y);
    let c1 = DVec2::new(p_max.x, p_min.y);
    let c2 = DVec2::new(p_max.x, p_max.y);
    let c3 = DVec2::new(p_min.x, p_max.y);

    let push_seg = |lines: &mut Vec<GpuLineVertex>, a: DVec2, b: DVec2, col: [f32; 4]| {
        let w0 = (frame.to_world(a) + lift).as_vec3().to_array();
        let w1 = (frame.to_world(b) + lift).as_vec3().to_array();
        push_line(lines, w0, w1, 0, col);
    };

    push_seg(lines, c0, c1, box_col);
    push_seg(lines, c1, c2, box_col);
    push_seg(lines, c2, c3, box_col);
    push_seg(lines, c3, c0, box_col);
    if state != BadgeState::Normal {
        // Double outline = clear hover / selection highlight.
        let k = 0.82;
        let (d0, d1, d2, d3) = (
            center_uv + (c0 - center_uv) * k,
            center_uv + (c1 - center_uv) * k,
            center_uv + (c2 - center_uv) * k,
            center_uv + (c3 - center_uv) * k,
        );
        push_seg(lines, d0, d1, box_col);
        push_seg(lines, d1, d2, box_col);
        push_seg(lines, d2, d3, box_col);
        push_seg(lines, d3, d0, box_col);
    }

    let gw = 1.3 * pt_scale;
    let gh = 1.3 * pt_scale;

    match glyph {
        BadgeGlyph::Horizontal => {
            push_seg(lines, center_uv + DVec2::new(-gw, 0.0), center_uv + DVec2::new(gw, 0.0), glyph_col);
        }
        BadgeGlyph::Vertical => {
            push_seg(lines, center_uv + DVec2::new(0.0, -gh), center_uv + DVec2::new(0.0, gh), glyph_col);
        }
        BadgeGlyph::Parallel => {
            let off = 0.5 * pt_scale;
            push_seg(lines, center_uv + DVec2::new(-off - gw * 0.3, -gh), center_uv + DVec2::new(-off + gw * 0.3, gh), glyph_col);
            push_seg(lines, center_uv + DVec2::new(off - gw * 0.3, -gh), center_uv + DVec2::new(off + gw * 0.3, gh), glyph_col);
        }
        BadgeGlyph::Tangent => {
            let r = gh * 0.45;
            let cc = center_uv + DVec2::new(-gw * 0.35, 0.0);
            let n = 12;
            for i in 0..n {
                let th0 = (i as f64) * std::f64::consts::TAU / (n as f64);
                let th1 = ((i + 1) as f64) * std::f64::consts::TAU / (n as f64);
                let a = cc + DVec2::new(th0.cos(), th0.sin()) * r;
                let b = cc + DVec2::new(th1.cos(), th1.sin()) * r;
                push_seg(lines, a, b, glyph_col);
            }
            push_seg(lines, center_uv + DVec2::new(-gw * 0.35, -r), center_uv + DVec2::new(gw * 0.8, -r), glyph_col);
        }
        BadgeGlyph::Equal => {
            let off = 0.5 * pt_scale;
            push_seg(lines, center_uv + DVec2::new(-gw, off), center_uv + DVec2::new(gw, off), glyph_col);
            push_seg(lines, center_uv + DVec2::new(-gw, -off), center_uv + DVec2::new(gw, -off), glyph_col);
        }
        BadgeGlyph::Concentric => {
            let n = 12;
            for r in [gh * 0.75, gh * 0.38] {
                for i in 0..n {
                    let th0 = (i as f64) * std::f64::consts::TAU / (n as f64);
                    let th1 = ((i + 1) as f64) * std::f64::consts::TAU / (n as f64);
                    let a = center_uv + DVec2::new(th0.cos(), th0.sin()) * r;
                    let b = center_uv + DVec2::new(th1.cos(), th1.sin()) * r;
                    push_seg(lines, a, b, glyph_col);
                }
            }
        }
        BadgeGlyph::Midpoint => {
            push_seg(lines, center_uv + DVec2::new(-gw, 0.0), center_uv + DVec2::new(gw, 0.0), glyph_col);
            let r = 0.5 * pt_scale;
            let n = 8;
            for i in 0..n {
                let th0 = (i as f64) * std::f64::consts::TAU / (n as f64);
                let th1 = ((i + 1) as f64) * std::f64::consts::TAU / (n as f64);
                let a = center_uv + DVec2::new(th0.cos(), th0.sin()) * r;
                let b = center_uv + DVec2::new(th1.cos(), th1.sin()) * r;
                push_seg(lines, a, b, glyph_col);
            }
        }
        BadgeGlyph::Coincident => {
            push_seg(lines, center_uv + DVec2::new(-gw, -gh), center_uv + DVec2::new(gw, gh), glyph_col);
            push_seg(lines, center_uv + DVec2::new(-gw, gh), center_uv + DVec2::new(gw, -gh), glyph_col);
        }
        BadgeGlyph::Fix => {
            // Ground symbol: stem + three shrinking bars.
            push_seg(lines, center_uv + DVec2::new(0.0, gh), center_uv + DVec2::new(0.0, -0.1 * gh), glyph_col);
            for (k, w) in [(0.0, 1.0), (1.0, 0.62), (2.0, 0.28)] {
                let y = -0.1 * gh - k * 0.45 * gh;
                push_seg(lines, center_uv + DVec2::new(-gw * w, y), center_uv + DVec2::new(gw * w, y), glyph_col);
            }
        }
        BadgeGlyph::Symmetric => {
            push_seg(lines, center_uv + DVec2::new(-gw, 0.0), center_uv + DVec2::new(gw, 0.0), glyph_col);
            let r = 0.35 * pt_scale;
            let dy = gh * 0.65;
            for cy in [dy, -dy] {
                let dot_c = center_uv + DVec2::new(0.0, cy);
                let n = 8;
                for i in 0..n {
                    let th0 = (i as f64) * std::f64::consts::TAU / (n as f64);
                    let th1 = ((i + 1) as f64) * std::f64::consts::TAU / (n as f64);
                    let a = dot_c + DVec2::new(th0.cos(), th0.sin()) * r;
                    let b = dot_c + DVec2::new(th1.cos(), th1.sin()) * r;
                    push_seg(lines, a, b, glyph_col);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::DatumPlane;
    use inventia_protocol::SketchPlaneRef;

    #[test]
    fn test_sketch_constraint_badges_staggering_and_hover() {
        let mut sketch = SketchData::new(1, "TestBadges".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(50.0, 0.0),
            DVec2::new(0.0, 30.0),
            DVec2::new(50.0, 30.0),
        ];
        sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        sketch.constraints = vec![
            SketchConstraint::Horizontal { p0: 0, p1: 1 },
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
            SketchConstraint::Equal { curve_a: 1, curve_b: 2 },
        ];
        sketch.visible = true;

        // 1. Hover line 1 only (show_all = false)
        let overlay_hover = SketchOverlayInput {
            active_sketch: Some(&sketch),
            hovered_sketch_curve_id: Some(1),
            show_all_sketch_constraints: false,
            ..Default::default()
        };
        let mut geom = BuiltGpuGeometry::default();
        append_sketch(&mut geom, &sketch, true, &overlay_hover);

        // Should have generated badge lines for Horizontal, Parallel, Equal on line 1 and partner line 2
        let badge_lines: Vec<_> = geom
            .line_verts
            .iter()
            .filter(|v| (v.color[0] - 0.95).abs() < 1e-2 && (v.color[1] - 0.98).abs() < 1e-2)
            .collect();
        assert!(!badge_lines.is_empty(), "Hovering constrained curve must emit constraint badges");

        // 2. Show all constraints (show_all = true)
        let overlay_all = SketchOverlayInput {
            active_sketch: Some(&sketch),
            show_all_sketch_constraints: true,
            ..Default::default()
        };
        let mut geom_all = BuiltGpuGeometry::default();
        append_sketch(&mut geom_all, &sketch, true, &overlay_all);

        let badge_lines_all: Vec<_> = geom_all
            .line_verts
            .iter()
            .filter(|v| (v.color[0] - 0.95).abs() < 1e-2 && (v.color[1] - 0.98).abs() < 1e-2)
            .collect();
        assert!(badge_lines_all.len() >= badge_lines.len());
    }

    #[test]
    fn test_preview_is_construction_dashed() {
        let overlay = SketchOverlayInput {
            preview_segments: &[(DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0))],
            preview_is_construction: true,
            active_sketch: Some(&SketchData::new(2, "PreviewSk".to_string(), SketchPlaneRef::Datum(DatumPlane::Top))),
            ..Default::default()
        };

        let geom = crate::scene_builder::build_dynamic_overlay(&[], &overlay, None);
        // Should contain dashed construction lines: color [0.48, 0.52, 0.62, 0.85]
        let dashed_verts: Vec<_> = geom
            .line_verts
            .iter()
            .filter(|v| {
                (v.color[0] - 0.48).abs() < 1e-2
                    && (v.color[1] - 0.52).abs() < 1e-2
                    && (v.color[2] - 0.62).abs() < 1e-2
            })
            .collect();
        // 40mm line with period 4.0mm (2.5 dash + 1.5 gap) yields 10 dashes = 20 vertices
        assert_eq!(dashed_verts.len(), 20, "preview_is_construction must render preview segments as dashed construction lines");
    }

    #[test]
    fn test_passive_sketch_never_renders_constraint_badges() {
        let mut sketch = SketchData::new(1, "PassiveSk".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(50.0, 0.0)];
        sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        sketch.constraints = vec![SketchConstraint::Horizontal { p0: 0, p1: 1 }];
        sketch.visible = true;

        let overlay = SketchOverlayInput {
            show_all_sketch_constraints: true,
            hovered_sketch_curve_id: Some(1),
            ..Default::default()
        };
        let mut geom = BuiltGpuGeometry::default();
        // Render as passive sketch (is_active = false)
        append_sketch(&mut geom, &sketch, false, &overlay);

        let badge_lines: Vec<_> = geom
            .line_verts
            .iter()
            .filter(|v| (v.color[0] - 0.95).abs() < 1e-2 && (v.color[1] - 0.98).abs() < 1e-2)
            .collect();
        assert!(badge_lines.is_empty(), "Passive sketches must never show constraint badges");
    }

    #[test]
    fn test_pick_sketch_constraint_badge() {
        let mut sketch = SketchData::new(1, "PickSk".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(50.0, 0.0),
            DVec2::new(0.0, 30.0),
            DVec2::new(50.0, 30.0),
        ];
        sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        sketch.constraints = vec![
            SketchConstraint::Horizontal { p0: 0, p1: 1 },
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
        ];

        let pt_scale = 1.0;
        let layout = layout_constraint_badges(&sketch, pt_scale, |_, _| true);
        // Horizontal on line 1, Parallel on line 1 and on line 2.
        assert_eq!(layout.len(), 3);
        for b in &layout {
            let hit = pick_sketch_constraint_badge(&sketch, b.center, pt_scale);
            assert_eq!(hit, Some(b.constraint_idx), "badge center must pick its own constraint");
        }
        // Badges sharing line 1 are stacked side by side without overlapping.
        let on_line1: Vec<_> = layout.iter().filter(|b| b.host == EntityKey::Curve(1)).collect();
        assert_eq!(on_line1.len(), 2);
        let gap = (on_line1[0].center - on_line1[1].center).length();
        assert!(gap >= 2.0 * on_line1[0].half_size_mm, "stacked badges overlap: {gap}");
        // Badges never cover their host geometry: line 1 is y = 0.
        for b in &on_line1 {
            assert!(b.center.y.abs() > b.half_size_mm * 1.5, "badge overlaps the line: {:?}", b.center);
        }
        // Clicking the line itself must not hit a badge.
        assert_eq!(pick_sketch_constraint_badge(&sketch, DVec2::new(25.0, 0.0), pt_scale), None);

        let miss = pick_sketch_constraint_badge(&sketch, DVec2::new(100.0, 100.0), pt_scale);
        assert_eq!(miss, None, "Miss should return None");
    }

    #[test]
    fn test_badges_are_fixed_screen_size_and_only_visible_ones_pick() {
        let mut sketch = SketchData::new(1, "Px".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(3.0, 0.0), DVec2::new(0.0, 5.0), DVec2::new(3.0, 5.0)];
        sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        sketch.constraints = vec![SketchConstraint::Horizontal { p0: 0, p1: 1 }, SketchConstraint::Horizontal { p0: 2, p1: 3 }];

        // Badge size scales with camera distance (i.e. constant in pixels), never in fixed mm.
        let near = sketch_overlay_pt_scale(20.0);
        let far = sketch_overlay_pt_scale(1000.0);
        let b_near = layout_constraint_badges(&sketch, near, |_, _| true)[0];
        let b_far = layout_constraint_badges(&sketch, far, |_, _| true)[0];
        assert!((b_far.half_size_mm / b_near.half_size_mm - 50.0).abs() < 1e-6);

        // Only badges of the hovered entity are pickable; hidden ones are not phantom targets.
        let vis_line1 = BadgeVisibility { hovered_curve: Some(1), ..Default::default() };
        let all = layout_constraint_badges(&sketch, near, |_, _| true);
        let on_line2 = all.iter().find(|b| b.constraint_idx == 1).unwrap();
        assert_eq!(pick_visible_constraint_badge(&sketch, on_line2.center, near, &vis_line1), None);
        let on_line1 = all.iter().find(|b| b.constraint_idx == 0).unwrap();
        assert_eq!(pick_visible_constraint_badge(&sketch, on_line1.center, near, &vis_line1), Some(0));
        // A hovered badge stays pickable even after the cursor left its entity.
        let vis_sticky = BadgeVisibility { hovered_constraint: Some(1), ..Default::default() };
        assert_eq!(pick_visible_constraint_badge(&sketch, on_line2.center, near, &vis_sticky), Some(1));
    }

    #[test]
    fn test_reference_entities_render_distinct_and_hide_internal_fix_badge() {
        let mut sketch = SketchData::new(1, "Ref".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0)];
        sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        sketch.constraints = vec![SketchConstraint::FixCurve { curve_id: 1 }];
        sketch.external_bindings = vec![inventia_protocol::ExternalRefBinding {
            source: inventia_protocol::ExternalRefSource::DatumAxis { is_vertical: false },
            local_pt_indices: vec![0, 1],
            local_curve_id: Some(1),
            dangling: false,
        }];
        assert!(layout_constraint_badges(&sketch, 1.0, |_, _| true).is_empty(), "reference lock is internal");
        let overlay = SketchOverlayInput { active_sketch: Some(&sketch), ..Default::default() };
        let mut geom = BuiltGpuGeometry::default();
        append_sketch(&mut geom, &sketch, true, &overlay);
        assert!(geom.line_verts.iter().any(|v| v.color == REFERENCE_COLOR), "reference curve uses the reference color");
    }

    /// The projected datum axis of a sketch is not drawn once the sketch is exited.
    #[test]
    fn test_passive_sketch_hides_datum_axis_reference() {
        let mut sketch = SketchData::new(1, "Axis".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(-50.0, 0.0), DVec2::new(50.0, 0.0)];
        sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        sketch.construction_curves = vec![1];
        sketch.external_bindings = vec![inventia_protocol::ExternalRefBinding {
            source: inventia_protocol::ExternalRefSource::DatumAxis { is_vertical: false },
            local_pt_indices: vec![0, 1],
            local_curve_id: Some(1),
            dangling: false,
        }];
        sketch.visible = true;
        let overlay = SketchOverlayInput::default();

        let mut passive = BuiltGpuGeometry::default();
        append_sketch(&mut passive, &sketch, false, &overlay);
        assert_eq!(passive.line_verts.len(), 0, "datum axis drawn in an exited sketch");

        let mut active = BuiltGpuGeometry::default();
        append_sketch(&mut active, &sketch, true, &overlay);
        assert!(!active.line_verts.is_empty(), "the active sketch still shows its axis");
    }

    /// Dimension line segments of a Top-plane sketch with one dimension, in sketch `uv`.
    fn dimension_segments(points: Vec<DVec2>, curves: Vec<SketchCurve>, kind: DimensionKind, label: DVec2) -> Vec<(DVec2, DVec2)> {
        let mut sketch = SketchData::new(1, "Dim".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = points;
        sketch.curves = curves;
        sketch.constraints = vec![SketchConstraint::Dimension {
            id: 77,
            kind,
            value_mm: 1.0,
            label_pos_uv: label,
            driven: false,
            tolerance: None,
            expression: None,
        }];
        let frame = sketch.plane.frame();
        let mut geom = BuiltGpuGeometry::default();
        append_dimension_witness_lines(&mut geom, &sketch, frame, DVec3::ZERO, &SketchOverlayInput::default());
        geom.line_verts
            .chunks(2)
            .map(|v| {
                let w = |p: [f32; 4]| frame.to_uv(DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64));
                (w(v[0].pos_id), w(v[1].pos_id))
            })
            .collect()
    }

    /// Overlay unit (mm) of `SketchOverlayInput::default()`.
    fn default_unit() -> f64 {
        sketch_overlay_pt_scale(SketchOverlayInput::default().camera_distance_mm as f64)
    }

    fn angle_to(d: DVec2, axis: DVec2) -> f64 {
        let c = (d.normalize().dot(axis.normalize())).abs().clamp(0.0, 1.0);
        c.acos()
    }

    /// Arrowhead wings at `tip`: segments starting at the tip, `DIM_ARROW_UNITS` long.
    fn wings_at(segs: &[(DVec2, DVec2)], tip: DVec2) -> Vec<DVec2> {
        let len = DIM_ARROW_UNITS * default_unit();
        segs.iter()
            .filter_map(|&(a, b)| {
                if a.distance(tip) < 1e-4 {
                    Some(b)
                } else if b.distance(tip) < 1e-4 {
                    Some(a)
                } else {
                    None
                }
            })
            .filter(|w| (w.distance(tip) - len).abs() < 1e-4)
            .collect()
    }

    /// Linear dimensions are two witness lines plus a dimension line with arrowheads
    /// aligned to it (no diagonal ticks).
    #[test]
    fn test_linear_dimension_has_two_witness_lines_and_arrowheads() {
        let label = DVec2::new(20.0, -10.0);
        let segs = dimension_segments(
            vec![DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0)],
            vec![],
            DimensionKind::Horizontal { p0: 0, p1: 1 },
            label,
        );
        let witness: Vec<_> = segs.iter().filter(|(a, b)| (a.x - b.x).abs() < 1e-6).collect();
        assert_eq!(witness.len(), 2, "two witness lines: {segs:?}");
        for (x, w) in [(0.0, witness[0]), (40.0, witness[1])] {
            assert!(w.0.distance(DVec2::new(x, 0.0)) < 1e-6, "witness starts at the measured point: {w:?}");
            assert!(w.1.y < -10.0, "witness runs just past the dimension line: {w:?}");
        }
        for &(a, b) in &segs {
            if (a.x - b.x).abs() < 1e-6 {
                continue;
            }
            let ang = angle_to(b - a, DVec2::X);
            assert!(ang <= DIM_ARROW_HALF_ANGLE_RAD + 1e-6, "segment not aligned with the dimension line (tick?): {a:?}-{b:?}");
        }
        for tip in [DVec2::new(0.0, -10.0), DVec2::new(40.0, -10.0)] {
            let wings = wings_at(&segs, tip);
            assert_eq!(wings.len(), 2, "arrowhead at {tip:?}: {segs:?}");
            for w in wings {
                assert!((angle_to(w - tip, DVec2::X) - DIM_ARROW_HALF_ANGLE_RAD).abs() < 1e-6);
                assert!(w.x > 0.0 && w.x < 40.0, "arrows sit inside a wide span, pointing at the witness lines");
            }
        }

        // An aligned (Direct) dimension follows the same pattern along its own direction.
        let segs = dimension_segments(
            vec![DVec2::new(0.0, 0.0), DVec2::new(30.0, 30.0)],
            vec![],
            DimensionKind::Direct { p0: 0, p1: 1 },
            DVec2::new(5.0, 25.0),
        );
        let dir = DVec2::new(1.0, 1.0);
        let witness = segs.iter().filter(|(a, b)| angle_to(*b - *a, dir) > 1.5).count();
        assert_eq!(witness, 2, "two witness lines: {segs:?}");
        assert!(segs.iter().all(|(a, b)| angle_to(*b - *a, dir) > 1.5 || angle_to(*b - *a, dir) <= DIM_ARROW_HALF_ANGLE_RAD + 1e-6));
    }

    /// Radius and outside-circle diameter dimensions are a leader from the label with
    /// an arrow onto the rim.
    #[test]
    fn test_radius_and_outside_diameter_are_leaders_to_the_rim() {
        let label = DVec2::new(20.0, 15.0);
        let rim = DVec2::new(8.0, 6.0);
        for kind in [DimensionKind::Radius { curve_id: 1 }, DimensionKind::Diameter { curve_id: 1 }] {
            let segs = dimension_segments(
                vec![DVec2::ZERO],
                vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }],
                kind,
                label,
            );
            let gap = DIM_LABEL_GAP_HALF_UNITS * default_unit();
            let leader = segs.iter().any(|&(a, b)| {
                let (l, r) = if a.distance(rim) < 1e-6 { (b, a) } else { (a, b) };
                r.distance(rim) < 1e-6 && l.distance(label) <= gap + 1e-6 && angle_to(l - r, label - rim) < 1e-6
            });
            assert!(leader, "{kind:?}: leader from the label to the rim: {segs:?}");
            let wings = wings_at(&segs, rim);
            assert_eq!(wings.len(), 2, "{kind:?}: arrowhead on the rim: {segs:?}");
            for w in wings {
                assert!(w.length() > 10.0, "{kind:?}: arrow points at the rim from outside: {w:?}");
            }
            for &(a, b) in &segs {
                assert!(a.length() >= 10.0 - 1e-6 && b.length() >= 10.0 - 1e-6, "{kind:?}: nothing drawn inside the circle: {a:?}-{b:?}");
            }
        }
    }

    /// A diameter dimension with its label inside the circle is a chord through the
    /// center with two arrows at opposite rim points.
    #[test]
    fn test_inside_diameter_is_chord_with_two_arrows() {
        let label = DVec2::new(2.0, 1.0);
        let dir = label.normalize();
        let segs = dimension_segments(
            vec![DVec2::new(0.0, 0.0)],
            vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }],
            DimensionKind::Diameter { curve_id: 1 },
            label,
        );
        let along: Vec<(f64, f64)> = segs
            .iter()
            .filter(|(a, b)| angle_to(*b - *a, dir) < 1e-6 && a.perp_dot(dir).abs() < 1e-6)
            .map(|(a, b)| (a.dot(dir).min(b.dot(dir)), a.dot(dir).max(b.dot(dir))))
            .collect();
        let lo = along.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
        let hi = along.iter().map(|s| s.1).fold(f64::NEG_INFINITY, f64::max);
        assert!((lo + 10.0).abs() < 1e-6 && (hi - 10.0).abs() < 1e-6, "chord spans rim to rim through the center: {along:?}");
        for sign in [-1.0, 1.0] {
            let tip = dir * 10.0 * sign;
            let wings = wings_at(&segs, tip);
            assert_eq!(wings.len(), 2, "arrow at {tip:?}: {segs:?}");
            for w in wings {
                assert!(w.length() < 10.0, "arrow points outward at the rim: {w:?}");
            }
        }
    }

    /// Segments lying on the line `y = y0` (both ends), sorted by `x`, as `(x_min, x_max)`.
    fn runs_on_line(segs: &[(DVec2, DVec2)], y0: f64) -> Vec<(f64, f64)> {
        let mut runs: Vec<(f64, f64)> = segs
            .iter()
            .filter(|(a, b)| (a.y - y0).abs() < 1e-6 && (b.y - y0).abs() < 1e-6)
            .map(|(a, b)| (a.x.min(b.x), a.x.max(b.x)))
            .collect();
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        runs
    }

    /// The label is plain text that cuts the dimension line under it in two: linear and
    /// diameter dimension lines are two disconnected runs with a gap centered on the label.
    #[test]
    fn test_dimension_line_is_split_by_a_gap_at_the_label() {
        let g = DIM_LABEL_GAP_HALF_UNITS * default_unit();
        assert!(g > 0.0);

        let label = DVec2::new(20.0, -10.0);
        let segs = dimension_segments(
            vec![DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0)],
            vec![],
            DimensionKind::Horizontal { p0: 0, p1: 1 },
            label,
        );
        let runs = runs_on_line(&segs, -10.0);
        assert_eq!(runs.len(), 2, "linear dimension line split in two: {runs:?}");
        assert!((runs[0].0 - 0.0).abs() < 1e-6 && (runs[0].1 - (20.0 - g)).abs() < 1e-6, "{runs:?}");
        assert!((runs[1].0 - (20.0 + g)).abs() < 1e-6 && (runs[1].1 - 40.0).abs() < 1e-6, "{runs:?}");

        let label = DVec2::new(3.0, 0.0);
        let segs = dimension_segments(
            vec![DVec2::ZERO],
            vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }],
            DimensionKind::Diameter { curve_id: 1 },
            label,
        );
        let runs = runs_on_line(&segs, 0.0);
        assert_eq!(runs.len(), 2, "diameter chord split in two: {runs:?}");
        assert!((runs[0].0 + 10.0).abs() < 1e-6 && (runs[0].1 - (3.0 - g)).abs() < 1e-6, "{runs:?}");
        assert!((runs[1].0 - (3.0 + g)).abs() < 1e-6 && (runs[1].1 - 10.0).abs() < 1e-6, "{runs:?}");
        let center = 0.5 * (runs[0].1 + runs[1].0);
        assert!((center - label.x).abs() < 1e-6, "gap centered on the label");
    }
}
