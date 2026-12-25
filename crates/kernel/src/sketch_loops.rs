pub use inventia_math::{ClassifiedLoops, triangulate_ccw_polygon};
use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, ExactWireSeg2D, PlaneFrame3, SketchConstraint, SketchCurve};
use inventia_protocol::{
    BRepSceneMesh, ExternalRefBinding, ExternalRefSource, FaceSurfaceKind, FeatureId, PartBody, PartId, RegionRef,
    SketchData, SketchSegment,
};

use crate::occt_ffi::OcctWireSegC;

#[derive(Clone, Debug, Default)]
pub struct ExactClassifiedWire {
    pub segs: Vec<OcctWireSegC>,
    pub wire_seg_offsets: Vec<u32>,
    pub parent_loop: Vec<i32>,
}

impl ExactClassifiedWire {
    pub fn num_loops(&self) -> usize {
        self.parent_loop.len()
    }

    pub fn is_empty(&self) -> bool {
        self.parent_loop.is_empty() || self.segs.is_empty()
    }
}

pub fn extract_planar_loops(points: &[DVec2], segments: &[SketchSegment]) -> ClassifiedLoops {
    let pairs: Vec<(usize, usize)> = segments.iter().map(|s| (s.start_idx, s.end_idx)).collect();
    inventia_math::extract_planar_loops(points, &pairs)
}

/// Updates `sketch.closed_loops` and `sketch.regions` in-place and returns the classified loops hierarchy.
pub fn refresh_sketch_loops(sketch: &mut SketchData) -> ClassifiedLoops {
    sketch.recompute_loops();
    profile_loops(sketch)
}

/// Whole-sketch profile loops, excluding construction curves and projected references.
fn profile_loops(sketch: &SketchData) -> ClassifiedLoops {
    let excluded = sketch.profile_excluded_curves();
    inventia_math::extract_sketch_regions_full(&sketch.points, &sketch.curves, &excluded, &sketch.constraints).0
}

/// Builds `ClassifiedLoops` from selected regions or defaults to the whole sketch profile.
pub fn build_classified_loops_for_regions(
    sketch: &SketchData,
    selected_regions: &[RegionRef],
) -> ClassifiedLoops {
    if selected_regions.is_empty() {
        return profile_loops(sketch);
    }

    let matching_selected: Vec<&RegionRef> = selected_regions
        .iter()
        .filter(|r| r.sketch_id == sketch.id)
        .collect();

    if matching_selected.is_empty() {
        return ClassifiedLoops {
            loops_ccw: Vec::new(),
            parent_loop: Vec::new(),
        };
    }

    let mut loops_ccw = Vec::new();
    let mut parent_loop = Vec::new();
    let is_selected = |index: u32| matching_selected.iter().any(|s| s.region_index == index);

    for sel in &matching_selected {
        if let Some(region) = sketch.regions.iter().find(|r| r.index == sel.region_index) {
            let is_child_of_selected = sketch.regions.iter().any(|other| {
                other.index != region.index && is_selected(other.index) && other.holes_ccw.contains(&region.outer_ccw)
            });
            if is_child_of_selected {
                continue;
            }

            let outer_idx = loops_ccw.len() as i32;
            loops_ccw.push(region.outer_ccw.clone());
            parent_loop.push(-1);

            // A hole filled by another selected region merges into this face; that region's own
            // holes (recursively, through further selected regions) stay holes of this face
            // (selecting two nested rings must not fill the unselected inner disc).
            let mut pending: Vec<&Vec<DVec2>> = region.holes_ccw.iter().rev().collect();
            let mut visited: Vec<u32> = vec![region.index];
            while let Some(hole_ccw) = pending.pop() {
                let filled_by = sketch
                    .regions
                    .iter()
                    .find(|r| r.outer_ccw == *hole_ccw && is_selected(r.index) && !visited.contains(&r.index));
                match filled_by {
                    Some(hr) => {
                        visited.push(hr.index);
                        pending.extend(hr.holes_ccw.iter().rev());
                    }
                    None => {
                        loops_ccw.push(hole_ccw.clone());
                        parent_loop.push(outer_idx);
                    }
                }
            }
        }
    }

    ClassifiedLoops {
        loops_ccw,
        parent_loop,
    }
}

pub fn build_exact_classified_wire(sketch: &SketchData, classified: &ClassifiedLoops) -> ExactClassifiedWire {
    let mut segs = Vec::new();
    let mut wire_seg_offsets = Vec::with_capacity(classified.loops_ccw.len() + 1);
    wire_seg_offsets.push(0u32);

    // Loops are already restricted to profile geometry (or to the picked regions); fitting them
    // against every curve lets regions bounded by imprinted host edges (excluded from the
    // whole-sketch profile) still resolve to exact circles / arcs.
    for (i, loop_ccw) in classified.loops_ccw.iter().enumerate() {
        let is_hole = classified.parent_loop.get(i).copied().unwrap_or(-1) >= 0;
        let exact_segs = inventia_math::fit_exact_wire_loop(
            loop_ccw,
            is_hole,
            &sketch.points,
            &sketch.curves,
            &[],
        );

        let segs_to_convert: Vec<ExactWireSeg2D> = if !exact_segs.is_empty() {
            exact_segs
        } else {
            let mut lines = Vec::new();
            let n = loop_ccw.len();
            if is_hole {
                for k in 0..n {
                    let p0 = loop_ccw[(n - k) % n];
                    let p1 = loop_ccw[(n - k - 1) % n];
                    lines.push(ExactWireSeg2D::Line { p0, p1 });
                }
            } else {
                for k in 0..n {
                    let p0 = loop_ccw[k];
                    let p1 = loop_ccw[(k + 1) % n];
                    lines.push(ExactWireSeg2D::Line { p0, p1 });
                }
            }
            lines
        };

        for seg in segs_to_convert {
            let c_seg = match seg {
                ExactWireSeg2D::Line { p0, p1 } => OcctWireSegC {
                    kind: 0,
                    p0: [p0.x, p0.y],
                    pmid: [0.0, 0.0],
                    p1: [p1.x, p1.y],
                    c2: [0.0; 2],
                },
                ExactWireSeg2D::Arc { p_start, p_mid, p_end } => OcctWireSegC {
                    kind: 1,
                    p0: [p_start.x, p_start.y],
                    pmid: [p_mid.x, p_mid.y],
                    p1: [p_end.x, p_end.y],
                    c2: [0.0; 2],
                },
                ExactWireSeg2D::Spline { control: [a, b, c, d] } => {
                    OcctWireSegC { kind: 3, p0: a.to_array(), pmid: b.to_array(), p1: d.to_array(), c2: c.to_array() }
                }
                ExactWireSeg2D::FullCircle { center, radius, cw } => OcctWireSegC {
                    kind: 2,
                    p0: [center.x, center.y],
                    pmid: [radius, if cw { 1.0 } else { 0.0 }],
                    p1: [0.0, 0.0],
                    c2: [0.0; 2],
                },
            };
            segs.push(c_seg);
        }
        wire_seg_offsets.push(segs.len() as u32);
    }

    ExactClassifiedWire {
        segs,
        wire_seg_offsets,
        parent_loop: classified.parent_loop.clone(),
    }
}

/// Persistent-naming tags of the profile segments of `wire`, in `wire.segs` order: the
/// sketch entity (curve id, or legacy segment index) each segment lies on, mixed with the sketch
/// id; 0 when no entity matches. A sweep names each side face from its segment's tag, so faces
/// keep their ids when the sketch geometry moves. Segments of one entity split by intersections
/// share a tag (the shim tells them apart geometrically).
pub fn profile_segment_tags(sketch: &SketchData, wire: &ExactClassifiedWire) -> Vec<u64> {
    segment_curves(sketch, wire)
        .into_iter()
        .map(|c| match c {
            SegmentCurve::Curve(id) => curve_tag(sketch, id),
            SegmentCurve::Segment(i) => splitmix64(sketch.id ^ splitmix64((2 << 32) | i as u64)),
            SegmentCurve::Unknown => 0,
        })
        .collect()
}

/// Naming tag of a sketch curve.
pub(crate) fn curve_tag(sketch: &SketchData, id: u32) -> u64 {
    splitmix64(sketch.id ^ splitmix64((1 << 32) | u64::from(id)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SegmentCurve {
    Curve(u32),
    /// Index into `SketchData::segments`.
    Segment(usize),
    Unknown,
}

/// The sketch entity each profile segment of `wire` lies on.
pub(crate) fn segment_curves(sketch: &SketchData, wire: &ExactClassifiedWire) -> Vec<SegmentCurve> {
    const TOL: f64 = 1e-5;
    let pts = &sketch.points;
    let pt = |i: usize| pts.get(i).copied();
    let mut curves: Vec<&SketchCurve> = sketch.curves.iter().collect();
    curves.sort_by_key(|c| c.id());

    let on_line = |a: DVec2, b: DVec2, p: DVec2| -> bool {
        let d = b - a;
        let l2 = d.length_squared();
        let t = if l2 > 1e-24 { ((p - a).dot(d) / l2).clamp(0.0, 1.0) } else { 0.0 };
        (a + d * t - p).length() <= TOL * (1.0 + d.length())
    };
    let seg_circle = |s: &OcctWireSegC| -> Option<(DVec2, f64)> {
        match s.kind {
            2 => Some((DVec2::new(s.p0[0], s.p0[1]), s.pmid[0])),
            1 => {
                let (a, b, c) = (DVec2::from_array(s.p0), DVec2::from_array(s.pmid), DVec2::from_array(s.p1));
                let d = 2.0 * (a.x * (b.y - c.y) + b.x * (c.y - a.y) + c.x * (a.y - b.y));
                if d.abs() < 1e-12 {
                    return None;
                }
                let (a2, b2, c2) = (a.length_squared(), b.length_squared(), c.length_squared());
                let u = DVec2::new(
                    (a2 * (b.y - c.y) + b2 * (c.y - a.y) + c2 * (a.y - b.y)) / d,
                    (a2 * (c.x - b.x) + b2 * (a.x - c.x) + c2 * (b.x - a.x)) / d,
                );
                Some((u, (a - u).length()))
            }
            _ => None,
        }
    };
    // A point on the arc's circle lies on the arc when it is on its sweep from start to end.
    let in_arc = |c: DVec2, s: DVec2, e: DVec2, ccw: bool, p: DVec2| -> bool {
        let ang = |v: DVec2| (v.y).atan2(v.x);
        let tau = std::f64::consts::TAU;
        let (a0, a1, ap) = (ang(s - c), ang(e - c), ang(p - c));
        let sweep = |from: f64, to: f64| (to - from).rem_euclid(tau);
        if ccw { sweep(a0, ap) <= sweep(a0, a1) + 1e-6 } else { sweep(ap, a0) <= sweep(a1, a0) + 1e-6 }
    };
    wire.segs
        .iter()
        .map(|s| {
            if s.kind == 0 {
                let (a, b) = (DVec2::from_array(s.p0), DVec2::from_array(s.p1));
                for c in &curves {
                    if let SketchCurve::Line { id, start_idx, end_idx } = **c
                        && let (Some(p), Some(q)) = (pt(start_idx), pt(end_idx))
                        && on_line(p, q, a)
                        && on_line(p, q, b)
                    {
                        return SegmentCurve::Curve(id);
                    }
                }
                for (i, seg) in sketch.segments.iter().enumerate() {
                    if let (Some(p), Some(q)) = (pt(seg.start_idx), pt(seg.end_idx))
                        && on_line(p, q, a)
                        && on_line(p, q, b)
                    {
                        return SegmentCurve::Segment(i);
                    }
                }
                SegmentCurve::Unknown
            } else if s.kind == 3 {
                let middle = inventia_math::bezier_at(&[s.p0, s.pmid, s.c2, s.p1].map(DVec2::from_array), 0.5);
                let on = |c: &&&SketchCurve| c.bezier(pts).is_some_and(|b| inventia_math::bezier_closest(&b, middle).1 <= 1e-3);
                curves.iter().find(on).map_or(SegmentCurve::Unknown, |c| SegmentCurve::Curve(c.id()))
            } else {
                let Some((center, radius)) = seg_circle(s) else { return SegmentCurve::Unknown };
                let probe = if s.kind == 2 { center + DVec2::new(radius, 0.0) } else { DVec2::from_array(s.pmid) };
                for c in &curves {
                    let hit = match **c {
                        SketchCurve::Circle { center_idx, radius_mm, .. } => pt(center_idx)
                            .is_some_and(|cc| (cc - center).length() <= TOL * (1.0 + radius) && (radius_mm - radius).abs() <= TOL * (1.0 + radius)),
                        SketchCurve::Arc { center_idx, start_idx, end_idx, ccw, .. } => {
                            match (pt(center_idx), pt(start_idx), pt(end_idx), c.radius(pts)) {
                                (Some(cc), Some(st), Some(en), Some(r)) => {
                                    (cc - center).length() <= TOL * (1.0 + radius)
                                        && (r - radius).abs() <= TOL * (1.0 + radius)
                                        && in_arc(cc, st, en, ccw, probe)
                                }
                                _ => false,
                            }
                        }
                        SketchCurve::Line { .. } | SketchCurve::Spline { .. } => false,
                    };
                    if hit {
                        return SegmentCurve::Curve(c.id());
                    }
                }
                SegmentCurve::Unknown
            }
        })
        .collect()
}

pub(crate) fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

pub fn build_exact_wire_for_regions(sketch: &SketchData, selected_regions: &[RegionRef]) -> ExactClassifiedWire {
    let classified = build_classified_loops_for_regions(sketch, selected_regions);
    build_exact_classified_wire(sketch, &classified)
}

// ---------------------------------------------------------------------------------------------
// External reference refresh (projected upstream geometry -> sketch reference entities)
// ---------------------------------------------------------------------------------------------

/// Everything upstream of a sketch that its external references may resolve against. Only
/// geometry that exists *before* the sketch in the feature order is present here, so references
/// to downstream parts/sketches/planes cannot resolve and are flagged dangling.
pub struct RefRefreshContext<'a> {
    pub dst_frame: PlaneFrame3,
    pub sketch_cache: &'a HashMap<FeatureId, SketchData>,
    pub plane_frames: &'a HashMap<FeatureId, PlaneFrame3>,
    /// Tessellated upstream part bodies (edge ids stamped exactly like the snapshot meshes).
    pub part_meshes: &'a [(PartId, BRepSceneMesh)],
    /// Part bodies of the previous rebuild (used to estimate where a vertex moved to).
    pub last_parts: &'a [PartBody],
}

/// Projected geometry of a resolved source in the destination sketch's UV frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProjectedRef {
    Point(DVec2),
    Line(DVec2, DVec2),
    Circle(DVec2, f64),
    Arc { center: DVec2, start: DVec2, end: DVec2 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalKind {
    Point,
    Line,
    Circle,
    Arc,
}

fn local_kind(sketch: &SketchData, b: &ExternalRefBinding) -> LocalKind {
    match b.local_curve_id.and_then(|cid| sketch.curves.iter().find(|c| c.id() == cid)) {
        Some(SketchCurve::Line { .. }) => LocalKind::Line,
        Some(SketchCurve::Circle { .. }) => LocalKind::Circle,
        Some(SketchCurve::Arc { .. }) => LocalKind::Arc,
        // Nothing projects to a spline.
        Some(SketchCurve::Spline { .. }) | None => LocalKind::Point,
    }
}

fn v3(p: &[f32; 3]) -> DVec3 {
    DVec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2]))
}

/// Classifies a tessellated edge: `Some((center_3d_on_plane_uv, radius))` when it is circular in
/// the destination plane.
fn fit_circle_uv(points: &[[f32; 3]], frame: &PlaneFrame3) -> Option<(DVec2, f64)> {
    let n = points.len();
    if n < 3 {
        return None;
    }
    let uv: Vec<DVec2> = points.iter().map(|p| frame.to_uv(v3(p))).collect();
    let closed = (uv[0] - uv[n - 1]).length() < 1e-3;
    let (a, b, c) = if closed && n >= 4 { (uv[0], uv[n / 3], uv[(2 * n) / 3]) } else { (uv[0], uv[n / 2], uv[n - 1]) };
    let ab = b - a;
    let ac = c - a;
    let d = 2.0 * ab.perp_dot(ac);
    if d.abs() < 1e-9 {
        return None;
    }
    let center = a + DVec2::new(ac.y * ab.length_squared() - ab.y * ac.length_squared(), ab.x * ac.length_squared() - ac.x * ab.length_squared()) / d;
    let r = (a - center).length();
    if !(r.is_finite() && r > 1e-3) {
        return None;
    }
    let tol = (0.05 * r).max(0.1);
    uv.iter().all(|p| ((*p - center).length() - r).abs() < tol).then_some((center, r))
}

/// Adds one host-face B-Rep edge (sampled polyline, world mm) to imprinted sketch geometry in
/// `frame`'s UV space. Exact edge kinds survive: a straight edge becomes one `Line`, a circular
/// edge a `Circle` (closed) or `Arc` (open) on its exact centre/radius, so profiles built from
/// the imprint stay analytic. Only other curves (splines, ellipses) fall back to chord lines.
pub(crate) fn imprint_edge(
    points: &mut Vec<DVec2>,
    curves: &mut Vec<SketchCurve>,
    next_curve_id: &mut u32,
    edge_points: &[[f32; 3]],
    frame: &PlaneFrame3,
) {
    if edge_points.len() < 2 {
        return;
    }
    let point_idx = |points: &mut Vec<DVec2>, p: DVec2| -> usize {
        if let Some(i) = points.iter().position(|q| (*q - p).length_squared() < 1e-6) {
            i
        } else {
            points.push(p);
            points.len() - 1
        }
    };
    let mut add_line = |points: &mut Vec<DVec2>, curves: &mut Vec<SketchCurve>, p0: DVec2, p1: DVec2| {
        if (p0 - p1).length_squared() < 1e-8 {
            return;
        }
        let (i0, i1) = (point_idx(points, p0), point_idx(points, p1));
        let exists = curves.iter().any(|c| match *c {
            SketchCurve::Line { start_idx, end_idx, .. } => (start_idx == i0 && end_idx == i1) || (start_idx == i1 && end_idx == i0),
            _ => false,
        });
        if i0 != i1 && !exists {
            curves.push(SketchCurve::Line { id: *next_curve_id, start_idx: i0, end_idx: i1 });
            *next_curve_id += 1;
        }
    };
    let uv: Vec<DVec2> = edge_points.iter().map(|p| frame.to_uv(v3(p))).collect();
    let n = uv.len();
    if is_straight(edge_points) {
        add_line(points, curves, uv[0], uv[n - 1]);
        return;
    }
    if n >= 5
        && let Some((center, r)) = fit_circle_uv(edge_points, frame)
        && uv.iter().all(|p| ((*p - center).length() - r).abs() <= (1e-3 * r).max(2e-3))
    {
        let closed = (uv[0] - uv[n - 1]).length() < 1e-3;
        if closed {
            let dup = curves.iter().any(|c| match *c {
                SketchCurve::Circle { center_idx, radius_mm, .. } => {
                    points.get(center_idx).is_some_and(|c0| (*c0 - center).length() < 1e-3) && (radius_mm - r).abs() < 1e-3
                }
                _ => false,
            });
            if !dup {
                let ci = point_idx(points, center);
                curves.push(SketchCurve::Circle { id: *next_curve_id, center_idx: ci, radius_mm: r });
                *next_curve_id += 1;
            }
        } else {
            let ang = |p: DVec2| (p - center).y.atan2((p - center).x);
            let two_pi = std::f64::consts::TAU;
            let a0 = ang(uv[0]);
            let rel = |p: DVec2| (ang(p) - a0).rem_euclid(two_pi);
            // Counter-clockwise when the sampled interior lies inside the CCW sweep start -> end.
            let ccw = rel(uv[n / 2]) < rel(uv[n - 1]);
            let ci = point_idx(points, center);
            let si = point_idx(points, uv[0]);
            let ei = point_idx(points, uv[n - 1]);
            curves.push(SketchCurve::Arc { id: *next_curve_id, center_idx: ci, start_idx: si, end_idx: ei, ccw });
            *next_curve_id += 1;
        }
        return;
    }
    for w in uv.windows(2) {
        add_line(points, curves, w[0], w[1]);
    }
}

fn is_straight(points: &[[f32; 3]]) -> bool {
    if points.len() < 2 {
        return false;
    }
    let p0 = v3(&points[0]);
    let p1 = v3(&points[points.len() - 1]);
    let d = p1 - p0;
    let len = d.length();
    if len < 1e-6 {
        return false;
    }
    let dir = d / len;
    points.iter().all(|p| {
        let q = v3(p) - p0;
        (q - dir * q.dot(dir)).length() < 1e-3_f64.max(1e-4 * len)
    })
}

/// Same projection the client uses for planes: the intersection line of `plane` with `dst`.
pub fn plane_intersection_line_uv(plane: &PlaneFrame3, dst: &PlaneFrame3) -> Option<(DVec2, DVec2)> {
    let pn = plane.normal;
    if pn.cross(dst.normal).length() <= 1e-4 {
        return None;
    }
    let a = dst.u_axis.dot(pn);
    let b = dst.v_axis.dot(pn);
    let c = (plane.origin - dst.origin).dot(pn);
    let denom = a * a + b * b;
    if denom <= 1e-8 {
        return None;
    }
    let uv0 = DVec2::new(a, b) * (c / denom);
    let t2 = DVec2::new(-b, a).normalize();
    Some((uv0 - t2 * 2000.0, uv0 + t2 * 2000.0))
}

/// Estimates where an old world position on `part_id` moved to, by mapping it through the
/// change of the part's bounding box since the previous rebuild.
pub fn expected_position(old: DVec3, part_id: PartId, last_parts: &[PartBody], mesh: &BRepSceneMesh) -> DVec3 {
    let (Some(new_b), Some(old_b)) =
        (mesh.bounds, last_parts.iter().find(|p| p.part_id == part_id).and_then(|p| p.mesh.bounds))
    else {
        return old;
    };
    let mut out = DVec3::ZERO;
    for k in 0..3 {
        let old_span = f64::from(old_b.max[k] - old_b.min[k]);
        let new_span = f64::from(new_b.max[k] - new_b.min[k]);
        out[k] = if old_span > 1e-4 {
            let t = ((old[k] - f64::from(old_b.min[k])) / old_span).clamp(0.0, 1.0);
            f64::from(new_b.min[k]) + t * new_span
        } else {
            old[k] + f64::from(new_b.center()[k] - old_b.center()[k])
        };
    }
    out
}

/// Resolves one source against upstream geometry. Returns the refreshed source (with updated
/// last-known geometry / ids) and its projection, or `None` when it cannot be resolved.
fn resolve_source(
    source: &ExternalRefSource,
    kind: LocalKind,
    ctx: &RefRefreshContext<'_>,
) -> Option<(ExternalRefSource, ProjectedRef)> {
    let dst = &ctx.dst_frame;
    let mesh_of = |pid: PartId| ctx.part_meshes.iter().find(|(p, _)| *p == pid).map(|(_, m)| m);
    match source {
        ExternalRefSource::DatumAxis { .. } => None,
        ExternalRefSource::SketchPoint { sketch_id, pt_idx } => {
            let src = ctx.sketch_cache.get(sketch_id)?;
            let p = *src.points.get(*pt_idx)?;
            Some((source.clone(), ProjectedRef::Point(dst.to_uv(src.plane.frame().to_world(p)))))
        }
        ExternalRefSource::SketchCurve { sketch_id, curve_id } => {
            let src = ctx.sketch_cache.get(sketch_id)?;
            let f = src.plane.frame();
            let proj = |i: usize| src.points.get(i).map(|p| dst.to_uv(f.to_world(*p)));
            let pr = match *src.curves.iter().find(|c| c.id() == *curve_id)? {
                SketchCurve::Line { start_idx, end_idx, .. } => ProjectedRef::Line(proj(start_idx)?, proj(end_idx)?),
                SketchCurve::Circle { center_idx, radius_mm, .. } => ProjectedRef::Circle(proj(center_idx)?, radius_mm),
                SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                    ProjectedRef::Arc { center: proj(center_idx)?, start: proj(start_idx)?, end: proj(end_idx)? }
                }
                SketchCurve::Spline { .. } => return None,
            };
            Some((source.clone(), pr))
        }
        ExternalRefSource::CustomPlane { .. } | ExternalRefSource::DatumPlane { .. } => {
            let pf = &match source {
                ExternalRefSource::CustomPlane { plane_id } => *ctx.plane_frames.get(plane_id)?,
                ExternalRefSource::DatumPlane { plane } => PlaneFrame3::from_datum(*plane),
                _ => unreachable!(),
            };
            let pr = match kind {
                LocalKind::Point => ProjectedRef::Point(dst.to_uv(pf.origin)),
                _ => {
                    let (a, b) = plane_intersection_line_uv(pf, dst)?;
                    ProjectedRef::Line(a, b)
                }
            };
            Some((source.clone(), pr))
        }
        ExternalRefSource::PartVertex { part_id, local_pos_mm, edge_id, at_end } => {
            let mesh = mesh_of(*part_id)?;
            let old = DVec3::from_array(*local_pos_mm);
            let by_id = edge_id.and_then(|eid| {
                let e = mesh.edges.iter().find(|e| e.edge_id == eid && e.points_mm.len() >= 2)?;
                let p = if *at_end { e.points_mm.last()? } else { e.points_mm.first()? };
                Some((eid, *at_end, v3(p)))
            });
            let found = by_id.or_else(|| {
                let expected = expected_position(old, *part_id, ctx.last_parts, mesh);
                mesh.edges
                    .iter()
                    .filter(|e| e.points_mm.len() >= 2)
                    .flat_map(|e| {
                        [(e.edge_id, false, v3(&e.points_mm[0])), (e.edge_id, true, v3(&e.points_mm[e.points_mm.len() - 1]))]
                    })
                    .min_by(|a, b| (a.2 - expected).length().total_cmp(&(b.2 - expected).length()))
            })?;
            let (eid, end, pos) = found;
            Some((
                ExternalRefSource::PartVertex { part_id: *part_id, local_pos_mm: pos.to_array(), edge_id: Some(eid), at_end: end },
                ProjectedRef::Point(dst.to_uv(pos)),
            ))
        }
        ExternalRefSource::PartEdge { part_id, edge_id, p0_mm, p1_mm } => {
            let mesh = mesh_of(*part_id)?;
            let old0 = DVec3::from_array(*p0_mm);
            let old1 = DVec3::from_array(*p1_mm);
            // Point references bound to an edge are always circle/arc centers.
            let want_circle = matches!(kind, LocalKind::Circle | LocalKind::Point);
            let exp0 = expected_position(old0, *part_id, ctx.last_parts, mesh);
            let exp1 = expected_position(old1, *part_id, ctx.last_parts, mesh);
            let exp_mid = 0.5 * (exp0 + exp1);
            let old_dir = (old1 - old0).normalize_or_zero();

            // Candidate check for one mesh edge; returns (score, refreshed source, projection).
            let evaluate = |e: &inventia_protocol::EdgePolyline| -> Option<(f64, ExternalRefSource, ProjectedRef)> {
                let pts = &e.points_mm;
                if pts.len() < 2 {
                    return None;
                }
                let first = v3(&pts[0]);
                let last = v3(&pts[pts.len() - 1]);
                if want_circle {
                    let (c, r) = fit_circle_uv(pts, dst)?;
                    let score = (dst.to_world(c) - exp_mid).length();
                    let pr = if kind == LocalKind::Point { ProjectedRef::Point(c) } else { ProjectedRef::Circle(c, r) };
                    return Some((
                        score,
                        ExternalRefSource::PartEdge { part_id: *part_id, edge_id: e.edge_id, p0_mm: first.to_array(), p1_mm: last.to_array() },
                        pr,
                    ));
                }
                // Straight reference: the whole edge if straight, else the polyline segment closest
                // to the old segment (curved non-circular edges are referenced per segment).
                let (q0, q1) = if is_straight(pts) {
                    (first, last)
                } else {
                    pts.windows(2)
                        .map(|w| (v3(&w[0]), v3(&w[1])))
                        .min_by(|a, b| {
                            ((a.0 + a.1) * 0.5 - exp_mid).length().total_cmp(&((b.0 + b.1) * 0.5 - exp_mid).length())
                        })?
                };
                let dir = (q1 - q0).normalize_or_zero();
                let align = dir.dot(old_dir).abs();
                if align < 0.85 {
                    return None;
                }
                let (q0, q1) = if (q0 - exp0).length_squared() <= (q1 - exp0).length_squared() { (q0, q1) } else { (q1, q0) };
                let score = ((q0 + q1) * 0.5 - exp_mid).length() + (1.0 - align) * 100.0;
                Some((
                    score,
                    ExternalRefSource::PartEdge { part_id: *part_id, edge_id: e.edge_id, p0_mm: q0.to_array(), p1_mm: q1.to_array() },
                    ProjectedRef::Line(dst.to_uv(q0), dst.to_uv(q1)),
                ))
            };

            let by_id = mesh.edges.iter().find(|e| e.edge_id == *edge_id).and_then(&evaluate);
            let best = by_id.or_else(|| {
                mesh.edges
                    .iter()
                    .filter_map(&evaluate)
                    .min_by(|a, b| a.0.total_cmp(&b.0))
            })?;
            Some((best.1, best.2))
        }
        ExternalRefSource::CylinderFace { part_id, face_id, axis_origin_mm, axis_dir, radius_mm } => {
            let mesh = mesh_of(*part_id)?;
            let old_origin = DVec3::from_array(*axis_origin_mm);
            let old_axis = DVec3::from_array(*axis_dir).normalize_or_zero();
            let cyl = |f: &inventia_protocol::FaceDescriptor| match f.kind {
                FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => Some((f.face_id, axis_origin, axis_dir, radius_mm)),
                _ => None,
            };
            let by_id = mesh.faces.iter().filter(|f| f.face_id == *face_id).find_map(cyl);
            let found = by_id.or_else(|| {
                let expected = expected_position(old_origin, *part_id, ctx.last_parts, mesh);
                mesh.faces
                    .iter()
                    .filter_map(cyl)
                    .filter(|(_, _, d, _)| d.normalize_or_zero().dot(old_axis).abs() > 0.85)
                    .min_by(|a, b| {
                        let da = (a.1 - expected).length() + (a.3 - radius_mm).abs();
                        let db = (b.1 - expected).length() + (b.3 - radius_mm).abs();
                        da.total_cmp(&db)
                    })
            })?;
            let (fid, origin, dir, r) = found;
            let c = dst.to_uv(origin);
            let pr = if kind == LocalKind::Point { ProjectedRef::Point(c) } else { ProjectedRef::Circle(c, r) };
            Some((
                ExternalRefSource::CylinderFace {
                    part_id: *part_id,
                    face_id: fid,
                    axis_origin_mm: origin.to_array(),
                    axis_dir: dir.to_array(),
                    radius_mm: r,
                },
                pr,
            ))
        }
    }
}

fn write_point(sketch: &mut SketchData, idx: usize, uv: DVec2, changed: &mut bool) {
    if idx >= sketch.points.len() || !uv.is_finite() {
        return;
    }
    if (sketch.points[idx] - uv).length_squared() > 1e-18 {
        *changed = true;
    }
    sketch.points[idx] = uv;
    for c in &mut sketch.constraints {
        if let SketchConstraint::FixPoint { pt_idx, target_uv } = c
            && *pt_idx == idx
        {
            *target_uv = uv;
        }
    }
}

/// Applies the projection to the binding's local reference entities.
fn apply_projection(sketch: &mut SketchData, binding_idx: usize, pr: ProjectedRef, changed: &mut bool) {
    let b = &sketch.external_bindings[binding_idx];
    let local_curve = b.local_curve_id.and_then(|cid| sketch.curves.iter().position(|c| c.id() == cid));
    let first_pt = b.local_pt_indices.first().copied();
    match (local_curve.map(|i| sketch.curves[i]), pr) {
        (Some(SketchCurve::Line { start_idx, end_idx, .. }), ProjectedRef::Line(a, bb)) => {
            write_point(sketch, start_idx, a, changed);
            write_point(sketch, end_idx, bb, changed);
        }
        (Some(SketchCurve::Circle { center_idx, .. }), ProjectedRef::Circle(c, r)) => {
            write_point(sketch, center_idx, c, changed);
            if let Some(SketchCurve::Circle { radius_mm, .. }) = local_curve.map(|i| &mut sketch.curves[i])
                && r.is_finite()
                && r > 0.0
            {
                if (*radius_mm - r).abs() > 1e-12 {
                    *changed = true;
                }
                *radius_mm = r;
            }
        }
        (Some(SketchCurve::Arc { center_idx, start_idx, end_idx, .. }), ProjectedRef::Arc { center, start, end }) => {
            write_point(sketch, center_idx, center, changed);
            write_point(sketch, start_idx, start, changed);
            write_point(sketch, end_idx, end, changed);
        }
        (None, ProjectedRef::Point(p)) | (None, ProjectedRef::Circle(p, _)) => {
            if let Some(i) = first_pt {
                write_point(sketch, i, p, changed);
            }
        }
        (None, ProjectedRef::Line(a, _)) => {
            if let Some(i) = first_pt {
                write_point(sketch, i, a, changed);
            }
        }
        _ => {}
    }
}

/// Re-projects every external reference of `sketch` from the current upstream geometry.
/// Unresolvable references (deleted or downstream sources) keep their last-known geometry and
/// are flagged `dangling`. Returns `true` when any reference coordinate changed.
pub fn refresh_external_bindings(sketch: &mut SketchData, ctx: &RefRefreshContext<'_>) -> bool {
    let mut changed = false;
    for bi in 0..sketch.external_bindings.len() {
        let b = &sketch.external_bindings[bi];
        if matches!(b.source, ExternalRefSource::DatumAxis { .. }) {
            // Own sketch axes are constant in the sketch frame.
            sketch.external_bindings[bi].dangling = false;
            continue;
        }
        let kind = local_kind(sketch, b);
        match resolve_source(&b.source, kind, ctx) {
            Some((src, pr)) => {
                sketch.external_bindings[bi].source = src;
                sketch.external_bindings[bi].dangling = false;
                apply_projection(sketch, bi, pr, &mut changed);
            }
            None => {
                sketch.external_bindings[bi].dangling = true;
            }
        }
    }
    changed
}

/// `true` when resolving this sketch's references needs tessellated upstream part meshes.
pub fn bindings_need_part_meshes(sketch: &SketchData) -> bool {
    sketch.external_bindings.iter().any(|b| b.source.part_id().is_some())
}
