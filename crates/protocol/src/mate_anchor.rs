#![forbid(unsafe_code)]

//! Geometry-associative mate references: inference of a [`MateAnchor`] from a picked frame and
//! re-resolution of the anchored frame from the CURRENT part geometry.
//!
//! Resolution rules (all part-local, mm):
//! - the anchored entity is re-found by persistent id when the id still names an entity of the
//!   same type with a compatible direction; otherwise by proximity of its geometric signature
//!   (kernel face/edge ids are canonical sort indices and can shift when topology is added or
//!   removed). If nothing compatible is left the anchor is DANGLING and the caller keeps the
//!   last frame (`anchor.fallback`).
//! - origin: `FaceCenter` = center of the planar face's 2D bounding box in its canonical
//!   in-plane basis (vertex average for non-planar faces); `PlanarFacePoint` = the same bounding
//!   box at relative `(u, v)`; `CylinderAxis` = point on the axis at relative axial position of
//!   the face extent; `CircularEdgeCenter` = circle center; `EdgeMidpoint` = arc-length
//!   midpoint; `EdgeEndpoint` = the end point closest to the previous origin.
//! - orientation: the previous frame is rotated by the minimal rotation taking the entity's
//!   previous reference direction (face normal / canonical axis / circle normal / edge
//!   direction) to the current one. A z that was along the entity's direction stays along it,
//!   and x stays as close as possible to the previous x.

use std::collections::HashMap;

use inventia_math::DVec3;
use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind, MateAnchorSignature, MateFrame};

use crate::features::{EdgeId, FaceId};
use crate::scene::{BRepSceneMesh, EdgePolyline, FaceSurfaceKind, PartBody};

pub const SIG_PLANE: u8 = 1;
pub const SIG_CYLINDER: u8 = 2;
pub const SIG_OTHER_FACE: u8 = 3;
pub const SIG_LINE: u8 = 10;
pub const SIG_CIRCLE: u8 = 11;
pub const SIG_CURVE: u8 = 12;

fn v3(p: [f32; 3]) -> DVec3 {
    DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)
}

/// Canonical in-plane x for a normal (same rule as the viewport mate-reference picker).
fn canonical_in_plane_x(z: DVec3) -> DVec3 {
    let x = if z.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
    (x - z * z.dot(x)).normalize_or_zero()
}

/// Sign-canonical axis direction (same rule as the kernel's face ordering).
fn canonical_axis(d: DVec3) -> DVec3 {
    let d = d.normalize_or_zero();
    if d.z < -1e-6 || (d.z.abs() <= 1e-6 && (d.y < -1e-6 || (d.y.abs() <= 1e-6 && d.x < 0.0))) { -d } else { d }
}

fn part_diag(mesh: &BRepSceneMesh) -> f64 {
    mesh.bounds
        .map(|b| (b.max - b.min).length() as f64)
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(100.0)
}

fn face_vertex_map(mesh: &BRepSceneMesh) -> HashMap<FaceId, Vec<DVec3>> {
    let mut map: HashMap<FaceId, Vec<DVec3>> = HashMap::new();
    for (i, &fid) in mesh.vertex_face_ids.iter().enumerate() {
        if let Some(&p) = mesh.positions_mm.get(i) {
            map.entry(fid).or_default().push(v3(p));
        }
    }
    map
}

fn face_avg_normal(mesh: &BRepSceneMesh, fid: FaceId) -> DVec3 {
    let mut s = DVec3::ZERO;
    for (i, &f) in mesh.vertex_face_ids.iter().enumerate() {
        if f == fid
            && let Some(&n) = mesh.normals.get(i)
        {
            s += v3(n);
        }
    }
    s.normalize_or_zero()
}

/// Evaluated geometry of one face.
#[derive(Clone, Copy, Debug)]
struct FaceGeom {
    surface: u8,
    /// Plane: normal. Cylinder: canonical axis. Other: average normal.
    dir: DVec3,
    /// Signature reference point (bbox center / axis midpoint / vertex average).
    ref_point: DVec3,
    radius: f64,
    area: f64,
    // Plane basis + uv bbox.
    plane_o: DVec3,
    px: DVec3,
    py: DVec3,
    uv_min: [f64; 2],
    uv_max: [f64; 2],
    // Cylinder axis param range.
    axis_o: DVec3,
    t_range: [f64; 2],
}

fn face_geom(mesh: &BRepSceneMesh, verts: &HashMap<FaceId, Vec<DVec3>>, fid: FaceId) -> Option<FaceGeom> {
    let desc = mesh.faces.iter().find(|f| f.face_id == fid)?;
    let empty = Vec::new();
    let vs = verts.get(&fid).unwrap_or(&empty);
    let mut g = FaceGeom {
        surface: SIG_OTHER_FACE,
        dir: DVec3::ZERO,
        ref_point: DVec3::ZERO,
        radius: 0.0,
        area: desc.area_mm2,
        plane_o: DVec3::ZERO,
        px: DVec3::X,
        py: DVec3::Y,
        uv_min: [0.0; 2],
        uv_max: [0.0; 2],
        axis_o: DVec3::ZERO,
        t_range: [0.0; 2],
    };
    match desc.kind {
        FaceSurfaceKind::Plane { origin, normal } => {
            let z = normal.normalize_or_zero();
            if z.length_squared() < 0.5 || !origin.is_finite() {
                return None;
            }
            let x = canonical_in_plane_x(z);
            let y = z.cross(x).normalize_or_zero();
            g.surface = SIG_PLANE;
            g.dir = z;
            g.plane_o = origin;
            g.px = x;
            g.py = y;
            if vs.is_empty() {
                g.ref_point = origin;
            } else {
                let mut mn = [f64::INFINITY; 2];
                let mut mx = [f64::NEG_INFINITY; 2];
                for &p in vs {
                    let d = p - origin;
                    let uv = [d.dot(x), d.dot(y)];
                    for k in 0..2 {
                        mn[k] = mn[k].min(uv[k]);
                        mx[k] = mx[k].max(uv[k]);
                    }
                }
                g.uv_min = mn;
                g.uv_max = mx;
                g.ref_point = origin + x * (0.5 * (mn[0] + mx[0])) + y * (0.5 * (mn[1] + mx[1]));
            }
        }
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
            let d = canonical_axis(axis_dir);
            if d.length_squared() < 0.5 || !axis_origin.is_finite() {
                return None;
            }
            g.surface = SIG_CYLINDER;
            g.dir = d;
            g.radius = radius_mm;
            g.axis_o = axis_origin;
            let (mut t0, mut t1) = (f64::INFINITY, f64::NEG_INFINITY);
            for &p in vs {
                let t = (p - axis_origin).dot(d);
                t0 = t0.min(t);
                t1 = t1.max(t);
            }
            if !t0.is_finite() {
                t0 = 0.0;
                t1 = 0.0;
            }
            g.t_range = [t0, t1];
            g.ref_point = axis_origin + d * (0.5 * (t0 + t1));
        }
        FaceSurfaceKind::Other => {
            if vs.is_empty() {
                return None;
            }
            g.dir = face_avg_normal(mesh, fid);
            g.ref_point = vs.iter().copied().sum::<DVec3>() / vs.len() as f64;
        }
    }
    Some(g)
}

/// Evaluated geometry of one edge polyline.
#[derive(Clone, Debug)]
struct EdgeGeom {
    surface: u8,
    dir: DVec3,
    ref_point: DVec3,
    radius: f64,
    length: f64,
    center: DVec3,
    start: DVec3,
    end: DVec3,
    mid: DVec3,
}

/// Circle through a polyline (3-point fit + tolerance check; same rule as the viewport picker).
fn fit_circle(pts: &[DVec3]) -> Option<(DVec3, DVec3, f64)> {
    let n = pts.len();
    if n < 3 {
        return None;
    }
    let closed = n >= 4 && (pts[0] - pts[n - 1]).length() <= 0.5;
    let eff = if closed { n - 1 } else { n };
    if eff < 3 {
        return None;
    }
    let (p0, p1, p2) = (pts[0], pts[eff / 3], pts[(2 * eff) / 3]);
    let (a, b) = (p1 - p0, p2 - p0);
    let nrm = a.cross(b);
    let nl = nrm.length();
    if nl < 1e-6 {
        return None;
    }
    let z = nrm / nl;
    let c = p0 + (a.length_squared() * b.cross(z) + b.length_squared() * z.cross(a)) / (2.0 * nl);
    let r = (p0 - c).length();
    if !(1e-3..=1e6).contains(&r) {
        return None;
    }
    let tol = (r * 0.15).clamp(0.05, 5.0);
    if pts.iter().any(|p| ((*p - c).length() - r).abs() > tol) {
        return None;
    }
    Some((c, z, r))
}

fn edge_geom(e: &EdgePolyline) -> Option<EdgeGeom> {
    let pts: Vec<DVec3> = e.points_mm.iter().map(|p| v3(*p)).collect();
    let (&start, &end) = (pts.first()?, pts.last()?);
    let mut length = 0.0;
    for w in pts.windows(2) {
        length += (w[1] - w[0]).length();
    }
    // Arc-length midpoint.
    let mut mid = start;
    if length > 0.0 {
        let half = 0.5 * length;
        let mut acc = 0.0;
        for w in pts.windows(2) {
            let l = (w[1] - w[0]).length();
            if acc + l >= half && l > 0.0 {
                mid = w[0] + (w[1] - w[0]) * ((half - acc) / l);
                break;
            }
            acc += l;
        }
    }
    let mut g = EdgeGeom {
        surface: SIG_CURVE,
        dir: canonical_axis(end - start),
        ref_point: mid,
        radius: 0.0,
        length,
        center: mid,
        start,
        end,
        mid,
    };
    if let Some((c, z, r)) = fit_circle(&pts) {
        g.surface = SIG_CIRCLE;
        g.dir = canonical_axis(z);
        g.radius = r;
        g.center = c;
        g.ref_point = c;
    } else {
        let d = (end - start).normalize_or_zero();
        let straight = d.length_squared() > 0.5
            && pts.iter().all(|p| {
                let v = *p - start;
                (v - d * v.dot(d)).length() < 1e-3 + 1e-4 * length
            });
        if straight {
            g.surface = SIG_LINE;
        }
    }
    Some(g)
}

fn face_kind_surface(kind: MateAnchorKind) -> u8 {
    match kind {
        MateAnchorKind::CylinderAxis => SIG_CYLINDER,
        MateAnchorKind::PlanarFacePoint => SIG_PLANE,
        _ => 0,
    }
}

fn is_edge_kind(kind: MateAnchorKind) -> bool {
    matches!(kind, MateAnchorKind::CircularEdgeCenter | MateAnchorKind::EdgeMidpoint | MateAnchorKind::EdgeEndpoint)
}

fn frame_dir(dir: DVec3) -> [f64; 3] {
    dir.to_array()
}

fn face_point(kind: MateAnchorKind, g: &FaceGeom, param: [f64; 2]) -> DVec3 {
    match (kind, g.surface) {
        (MateAnchorKind::CylinderAxis, _) => g.axis_o + g.dir * (g.t_range[0] + param[0] * (g.t_range[1] - g.t_range[0])),
        (MateAnchorKind::PlanarFacePoint, SIG_PLANE) => {
            g.plane_o
                + g.px * (g.uv_min[0] + param[0] * (g.uv_max[0] - g.uv_min[0]))
                + g.py * (g.uv_min[1] + param[1] * (g.uv_max[1] - g.uv_min[1]))
        }
        _ => g.ref_point,
    }
}

/// Anchor of a frame fixed in the part's own coordinates ([`MateAnchorKind::PartFrame`]).
pub fn part_frame_anchor(part_id: crate::PartId, frame: MateFrame) -> MateAnchor {
    MateAnchor { part_id, kind: MateAnchorKind::PartFrame, fallback: frame, ..Default::default() }
}

fn frames_coincide(a: &MateFrame, b: &MateFrame) -> bool {
    let close = |p: [f64; 3], q: [f64; 3]| (DVec3::from_array(p) - DVec3::from_array(q)).length() < 1e-6;
    close(a.origin_local_mm, b.origin_local_mm) && close(a.z_axis_local, b.z_axis_local) && close(a.x_axis_local, b.x_axis_local)
}

/// Infer the topology anchor of `frame` (part-local) on `part`: the face / edge entity whose
/// resolution reproduces the frame origin (and, for faces, its z axis). `hint_face` (the face
/// under the cursor at pick time) breaks ties. Returns None when no entity matches.
pub fn infer_mate_anchor(part: &PartBody, frame: &MateFrame, hint_face: Option<FaceId>) -> Option<MateAnchor> {
    if !frame.is_finite() {
        return None;
    }
    let mesh = &part.mesh;
    let frame = frame.normalized();
    // The frame of a mate reference fixed in the part's coordinates stays fixed for its mates,
    // even when a corner of the part happens to sit there.
    if part.mate_references.iter().any(|mc| {
        mc.anchor.as_ref().is_some_and(|a| a.kind == MateAnchorKind::PartFrame) && frames_coincide(&mc.resolved_frame().normalized(), &frame)
    }) {
        return Some(part_frame_anchor(part.part_id, frame));
    }
    let o = DVec3::from_array(frame.origin_local_mm);
    let z = DVec3::from_array(frame.z_axis_local);
    let diag = part_diag(mesh);
    let tol = 0.05 + 1e-4 * diag;
    let verts = face_vertex_map(mesh);

    // (rank, hint mismatch, distance, anchor)
    let mut best: Option<(u8, u8, f64, MateAnchor)> = None;
    let mut offer = |rank: u8, hint_ok: bool, dist: f64, anchor: MateAnchor| {
        let key = (rank, u8::from(!hint_ok), dist);
        if best.as_ref().is_none_or(|b| (key.0, key.1) < (b.0, b.1) || ((key.0, key.1) == (b.0, b.1) && key.2 < b.2)) {
            best = Some((key.0, key.1, key.2, anchor));
        }
    };
    let base = |kind: MateAnchorKind| MateAnchor {
        part_id: part.part_id,
        kind,
        face_id: 0,
        edge_id: 0,
        local_edge_index: 0,
        param: [0.0; 2],
        fallback: frame,
        signature: MateAnchorSignature::default(),
    };

    for e in &mesh.edges {
        let Some(g) = edge_geom(e) else { continue };
        let sig = MateAnchorSignature {
            surface: g.surface,
            ref_point_mm: g.ref_point.to_array(),
            dir: frame_dir(g.dir),
            radius_mm: g.radius,
            size: g.length,
        };
        let mk = |kind: MateAnchorKind, param: [f64; 2]| MateAnchor {
            edge_id: e.edge_id,
            local_edge_index: e.local_edge_index,
            param,
            signature: sig,
            ..base(kind)
        };
        if g.surface == SIG_CIRCLE {
            let d = (g.center - o).length();
            if d <= tol {
                offer(0, true, d, mk(MateAnchorKind::CircularEdgeCenter, [0.0; 2]));
            }
        }
        let is_closed = (g.end - g.start).length() <= 0.1;
        if !is_closed {
            for (which, p) in [(0.0, g.start), (1.0, g.end)] {
                let d = (p - o).length();
                if d <= tol {
                    offer(3, true, d, mk(MateAnchorKind::EdgeEndpoint, [which, 0.0]));
                }
            }
            let d = (g.mid - o).length();
            if d <= tol.max(0.02 * g.length) {
                offer(4, true, d, mk(MateAnchorKind::EdgeMidpoint, [0.0; 2]));
            }
        }
    }

    for f in &mesh.faces {
        let Some(g) = face_geom(mesh, &verts, f.face_id) else { continue };
        let hint_ok = hint_face.is_none_or(|h| h == f.face_id);
        let sig = MateAnchorSignature {
            surface: g.surface,
            ref_point_mm: g.ref_point.to_array(),
            dir: frame_dir(g.dir),
            radius_mm: g.radius,
            size: g.area,
        };
        let mk = |kind: MateAnchorKind, param: [f64; 2]| MateAnchor { face_id: f.face_id, param, signature: sig, ..base(kind) };
        match g.surface {
            SIG_CYLINDER => {
                if z.dot(g.dir).abs() < 0.99 {
                    continue;
                }
                let v = o - g.axis_o;
                let perp = (v - g.dir * v.dot(g.dir)).length();
                if perp > tol {
                    continue;
                }
                let t = v.dot(g.dir);
                let span = g.t_range[1] - g.t_range[0];
                let rel = if span.abs() > 1e-9 { (t - g.t_range[0]) / span } else { 0.5 };
                if !(-0.01..=1.01).contains(&rel) {
                    continue;
                }
                offer(1, hint_ok, perp, mk(MateAnchorKind::CylinderAxis, [rel.clamp(0.0, 1.0), 0.0]));
            }
            SIG_PLANE => {
                if z.dot(g.dir).abs() < 0.99 {
                    continue;
                }
                let d = o - g.plane_o;
                if d.dot(g.dir).abs() > tol {
                    continue;
                }
                let dc = (o - g.ref_point).length();
                if dc <= tol {
                    offer(2, hint_ok, dc, mk(MateAnchorKind::FaceCenter, [0.5, 0.5]));
                    continue;
                }
                let (u, v) = (d.dot(g.px), d.dot(g.py));
                let su = g.uv_max[0] - g.uv_min[0];
                let sv = g.uv_max[1] - g.uv_min[1];
                let ru = if su.abs() > 1e-9 { (u - g.uv_min[0]) / su } else { 0.5 };
                let rv = if sv.abs() > 1e-9 { (v - g.uv_min[1]) / sv } else { 0.5 };
                if (-0.01..=1.01).contains(&ru) && (-0.01..=1.01).contains(&rv) {
                    offer(5, hint_ok, 0.0, mk(MateAnchorKind::PlanarFacePoint, [ru, rv]));
                }
            }
            _ => {
                if z.dot(g.dir).abs() < 0.99 {
                    continue;
                }
                let dc = (o - g.ref_point).length();
                if dc <= tol {
                    offer(2, hint_ok, dc, mk(MateAnchorKind::FaceCenter, [0.5, 0.5]));
                }
            }
        }
    }
    best.map(|b| b.3)
}

/// The points of `part`'s edges other data can attach to (drawing annotations): the centre of
/// every circular edge, and the ends and midpoint of every open one. Each anchor is complete
/// (signature set, the point as `fallback` origin), ready for [`resolve_mate_anchor`].
pub fn edge_point_anchors(part: &PartBody) -> Vec<MateAnchor> {
    let mut out = Vec::new();
    for e in &part.mesh.edges {
        let Some(g) = edge_geom(e) else { continue };
        let mut push = |kind: MateAnchorKind, end: f64, p: DVec3| {
            out.push(MateAnchor {
                part_id: part.part_id,
                kind,
                edge_id: e.edge_id,
                local_edge_index: e.local_edge_index,
                param: [end, 0.0],
                fallback: MateFrame::new(p.to_array(), g.dir.to_array(), canonical_in_plane_x(g.dir).to_array()),
                signature: MateAnchorSignature {
                    surface: g.surface,
                    ref_point_mm: g.ref_point.to_array(),
                    dir: frame_dir(g.dir),
                    radius_mm: g.radius,
                    size: g.length,
                },
                ..Default::default()
            });
        };
        if g.surface == SIG_CIRCLE {
            push(MateAnchorKind::CircularEdgeCenter, 0.0, g.center);
        }
        if (g.end - g.start).length() > 0.1 {
            push(MateAnchorKind::EdgeEndpoint, 0.0, g.start);
            push(MateAnchorKind::EdgeEndpoint, 1.0, g.end);
            push(MateAnchorKind::EdgeMidpoint, 0.0, g.mid);
        }
    }
    out
}

fn anchor_origin(a: &MateAnchor) -> DVec3 {
    DVec3::from_array(a.fallback.origin_local_mm)
}

/// `a` and `b` are the same kind of point, on the same kind of edge, at the same place.
fn same_edge_point(a: &MateAnchor, b: &MateAnchor) -> bool {
    let dir = |a: &MateAnchor| DVec3::from_array(a.signature.dir);
    a.kind == b.kind
        && a.signature.surface == b.signature.surface
        && (a.signature.radius_mm - b.signature.radius_mm).abs() < 1e-2
        && dir(a).dot(dir(b)).abs() > 0.999
        && (anchor_origin(a) - anchor_origin(b)).length() < 1e-2
}

/// The edge point of `points` ([`edge_point_anchors`] of the current part) that `anchor` was
/// last found at. Unlike [`resolve_mate_anchor`] it never settles for a nearby edge.
pub fn find_edge_anchor<'a>(points: &'a [MateAnchor], anchor: &MateAnchor) -> Option<&'a MateAnchor> {
    points.iter().filter(|p| same_edge_point(p, anchor)).min_by_key(|p| p.edge_id != anchor.edge_id)
}

/// Where `anchor`, a point of `old`, is after the part was rebuilt as `new`. Edges are compared
/// by position and by relative position in the part's bounding box (the top edge of a part that
/// grew is still its top edge). An edge that was already there as another one is never taken,
/// so nothing jumps to a neighbour when its own edge goes. `None`: the edge is gone.
pub fn carry_edge_anchor(old: &PartBody, new: &PartBody, anchor: &MateAnchor) -> Option<MateAnchor> {
    let (old_points, new_points) = (edge_point_anchors(old), edge_point_anchors(new));
    let cur = find_edge_anchor(&old_points, anchor)?;
    let relative = |part: &PartBody, p: DVec3| {
        part.mesh.bounds.map_or(p, |b| {
            let (min, size) = (b.min.as_dvec3(), (b.max - b.min).as_dvec3());
            (p - min) / size.max(DVec3::splat(1e-6))
        })
    };
    let diag = part_diag(&new.mesh);
    let (at, rel) = (anchor_origin(cur), relative(old, anchor_origin(cur)));
    let mut best: Option<(f64, bool, &MateAnchor)> = None;
    for c in &new_points {
        let parallel = DVec3::from_array(c.signature.dir).dot(DVec3::from_array(cur.signature.dir)).abs() > 0.9;
        if c.kind != cur.kind || c.signature.surface != cur.signature.surface || !parallel {
            continue;
        }
        let p = anchor_origin(c);
        let other = |o: &MateAnchor| same_edge_point(o, c) && !same_edge_point(o, cur);
        if old_points.iter().any(other) {
            continue;
        }
        let score = (p - at).length().min((relative(new, p) - rel).length() * diag) + 2.0 * (c.signature.radius_mm - cur.signature.radius_mm).abs();
        let other_id = c.edge_id != cur.edge_id;
        if best.is_none_or(|(s, o, _)| score < s - 1e-6 || (score < s + 1e-6 && !other_id && o)) {
            best = Some((score, other_id, c));
        }
    }
    let (score, other_id, found) = best?;
    let bound = if other_id { (0.15 * diag).max(2.0) } else { 2.0 * diag + 10.0 };
    (score <= bound).then(|| found.clone())
}

/// Rotate the previous frame by the minimal rotation `old_dir -> new_dir` and move its origin.
fn carry_frame(prev: &MateFrame, old_dir: DVec3, new_dir: DVec3, origin: DVec3) -> MateFrame {
    let (px, _py, pz) = prev.orthonormal_basis();
    let (od, nd) = (old_dir.normalize_or_zero(), new_dir.normalize_or_zero());
    let rot = if od.length_squared() > 0.5 && nd.length_squared() > 0.5 && od.dot(nd) > -0.999 {
        glam::DQuat::from_rotation_arc(od, nd)
    } else {
        glam::DQuat::IDENTITY
    };
    let z = (rot * pz).normalize_or_zero();
    let mut x = rot * px;
    x = (x - z * z.dot(x)).normalize_or_zero();
    if x.length_squared() < 0.5 {
        x = canonical_in_plane_x(z);
    }
    MateFrame::new(origin.to_array(), z.to_array(), x.to_array())
}

/// Result of resolving an anchor against current geometry.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum AnchorResolution {
    /// Topology found: new frame and refreshed anchor (ids / signature / fallback updated).
    Resolved(MateFrame, MateAnchor),
    /// Topology no longer exists: keep `anchor.fallback`; the message says why.
    Dangling(String),
}

/// Re-derive the anchored frame from the CURRENT geometry of `part`.
pub fn resolve_mate_anchor(part: &PartBody, anchor: &MateAnchor) -> AnchorResolution {
    if anchor.kind == MateAnchorKind::PartFrame {
        return AnchorResolution::Resolved(anchor.fallback, anchor.clone());
    }
    let mesh = &part.mesh;
    let diag = part_diag(mesh);
    let sig = anchor.signature;
    let old_ref = if sig.surface == 0 { DVec3::from_array(anchor.fallback.origin_local_mm) } else { DVec3::from_array(sig.ref_point_mm) };
    let old_dir = DVec3::from_array(sig.dir);
    let penalty = (0.1 * diag).clamp(1.0, 20.0);
    let near_bound = (0.15 * diag).max(2.0);
    let far_bound = 2.0 * diag + 10.0;

    let accept = |id_match: bool, score: f64| (id_match && score <= far_bound) || score <= near_bound;

    if is_edge_kind(anchor.kind) {
        let want = if anchor.kind == MateAnchorKind::CircularEdgeCenter { SIG_CIRCLE } else { sig.surface };
        let mut best: Option<(f64, bool, EdgeGeom, &EdgePolyline)> = None;
        for e in &mesh.edges {
            let Some(g) = edge_geom(e) else { continue };
            if want != 0 && g.surface != want {
                continue;
            }
            if old_dir.length_squared() > 0.5 && (want == SIG_CIRCLE || want == SIG_LINE) && g.dir.dot(old_dir).abs() < 0.9 {
                continue;
            }
            let id_match = e.edge_id == anchor.edge_id;
            let dist = (g.ref_point - old_ref).length() + 2.0 * (g.radius - sig.radius_mm).abs();
            let score = dist + if id_match { 0.0 } else { penalty };
            if best.as_ref().is_none_or(|b| score < b.0) {
                best = Some((score, id_match, g, e));
            }
        }
        let Some((score, id_match, g, e)) = best else {
            return AnchorResolution::Dangling(format!("edge #{} of part #{} no longer exists", anchor.edge_id, anchor.part_id));
        };
        let raw = if id_match { score } else { score - penalty };
        if !accept(id_match, raw) {
            return AnchorResolution::Dangling(format!("edge #{} of part #{} no longer exists", anchor.edge_id, anchor.part_id));
        }
        let prev_o = DVec3::from_array(anchor.fallback.origin_local_mm);
        let origin = match anchor.kind {
            MateAnchorKind::CircularEdgeCenter => g.center,
            MateAnchorKind::EdgeMidpoint => g.mid,
            _ => {
                if (g.start - prev_o).length() <= (g.end - prev_o).length() { g.start } else { g.end }
            }
        };
        // Keep the direction sign continuous (canonical directions never flip by more than 90).
        let mut new_dir = g.dir;
        if old_dir.length_squared() > 0.5 && new_dir.dot(old_dir) < 0.0 {
            new_dir = -new_dir;
        }
        let frame = carry_frame(&anchor.fallback, old_dir, new_dir, origin);
        let mut out = anchor.clone();
        out.edge_id = e.edge_id;
        out.local_edge_index = e.local_edge_index;
        out.signature = MateAnchorSignature {
            surface: g.surface,
            ref_point_mm: g.ref_point.to_array(),
            dir: new_dir.to_array(),
            radius_mm: g.radius,
            size: g.length,
        };
        out.fallback = frame;
        return AnchorResolution::Resolved(frame, out);
    }

    let verts = face_vertex_map(mesh);
    let want = if sig.surface != 0 { sig.surface } else { face_kind_surface(anchor.kind) };
    let mut best: Option<(f64, bool, FaceGeom, FaceId)> = None;
    for f in &mesh.faces {
        let Some(g) = face_geom(mesh, &verts, f.face_id) else { continue };
        if want != 0 && g.surface != want {
            continue;
        }
        if old_dir.length_squared() > 0.5 {
            let c = g.dir.dot(old_dir);
            let ok = if g.surface == SIG_CYLINDER { c.abs() > 0.9 } else { c > 0.9 };
            if !ok {
                continue;
            }
        }
        let id_match = f.face_id == anchor.face_id;
        let dist = (g.ref_point - old_ref).length() + 2.0 * (g.radius - sig.radius_mm).abs();
        let score = dist + if id_match { 0.0 } else { penalty };
        if best.as_ref().is_none_or(|b| score < b.0) {
            best = Some((score, id_match, g, f.face_id));
        }
    }
    let Some((score, id_match, g, fid)) = best else {
        return AnchorResolution::Dangling(format!("face #{} of part #{} no longer exists", anchor.face_id, anchor.part_id));
    };
    let raw = if id_match { score } else { score - penalty };
    if !accept(id_match, raw) {
        return AnchorResolution::Dangling(format!("face #{} of part #{} no longer exists", anchor.face_id, anchor.part_id));
    }
    let origin = face_point(anchor.kind, &g, anchor.param);
    let mut new_dir = g.dir;
    if g.surface == SIG_CYLINDER && old_dir.length_squared() > 0.5 && new_dir.dot(old_dir) < 0.0 {
        new_dir = -new_dir;
    }
    if !origin.is_finite() {
        return AnchorResolution::Dangling(format!("face #{fid} of part #{} has degenerate geometry", anchor.part_id));
    }
    let frame = carry_frame(&anchor.fallback, old_dir, new_dir, origin);
    let mut out = anchor.clone();
    out.face_id = fid;
    out.signature = MateAnchorSignature {
        surface: g.surface,
        ref_point_mm: g.ref_point.to_array(),
        dir: new_dir.to_array(),
        radius_mm: g.radius,
        size: g.area,
    };
    out.fallback = frame;
    AnchorResolution::Resolved(frame, out)
}

// ---- replicate support ----------------------------------------------------------------------

/// Canonical frame (part-local; origin = signature reference point, z = plane normal /
/// canonical cylinder axis) and signature of face `fid` of `part`.
pub fn face_frame_and_signature(part: &PartBody, fid: FaceId) -> Option<(MateFrame, MateAnchorSignature)> {
    let verts = face_vertex_map(&part.mesh);
    let g = face_geom(&part.mesh, &verts, fid)?;
    let z = g.dir.normalize_or_zero();
    if z.length_squared() < 0.5 {
        return None;
    }
    let x = canonical_in_plane_x(z);
    let sig = MateAnchorSignature {
        surface: g.surface,
        ref_point_mm: g.ref_point.to_array(),
        dir: z.to_array(),
        radius_mm: g.radius,
        size: g.area,
    };
    Some((MateFrame::new(g.ref_point.to_array(), z.to_array(), x.to_array()), sig))
}

/// Two faces are "the same kind" for replication: same surface type and, for cylinders, the
/// same radius (0.5 % / 0.01 mm); planes and other faces: the same area (2 %). Pre-filter
/// replicate candidates on the client with this exact function.
pub fn face_signatures_match(a: &MateAnchorSignature, b: &MateAnchorSignature) -> bool {
    if a.surface != b.surface || a.surface == 0 || a.surface >= SIG_LINE {
        return false;
    }
    let close = |x: f64, y: f64, rel: f64, abs: f64| (x - y).abs() <= abs.max(rel * x.abs().max(y.abs()));
    match a.surface {
        SIG_CYLINDER => close(a.radius_mm, b.radius_mm, 0.005, 0.01),
        _ => close(a.size, b.size, 0.02, 0.01),
    }
}

/// Target-side face of a replicate seed mate on `part` (the part of the seed's target
/// instance): the connector `anchor` (else one inferred from `frame`) resolved to its face, with
/// that face's canonical frame and signature. Shared by the server handler and the client
/// pre-filter so both compare against the same face.
pub fn replicate_seed_face(
    part: &PartBody,
    frame: &MateFrame,
    anchor: Option<&MateAnchor>,
) -> Result<(FaceId, MateFrame, MateAnchorSignature), &'static str> {
    let anchor = match anchor {
        Some(a) => a.clone(),
        None => infer_mate_anchor(part, frame, None).ok_or("the target reference of the seed mate is not attached to geometry")?,
    };
    let fid = anchor_face(part, &anchor).ok_or("the target reference of the seed mate is not on a face (or hole edge)")?;
    let (face_frame, sig) = face_frame_and_signature(part, fid).ok_or("the seed face has no usable geometry")?;
    Ok((fid, face_frame, sig))
}

/// `true` if face `fid` of `part` can receive a replica of a seed whose target face has
/// signature `seed` (see [`face_signatures_match`]).
pub fn replicate_target_matches(part: &PartBody, fid: FaceId, seed: &MateAnchorSignature) -> bool {
    face_frame_and_signature(part, fid).is_some_and(|(_, sig)| face_signatures_match(seed, &sig))
}

/// The face an anchor is attached to: its `face_id`, or for a circular edge the cylinder face
/// whose axis passes through the circle center with the same radius.
pub fn anchor_face(part: &PartBody, anchor: &MateAnchor) -> Option<FaceId> {
    if anchor.face_id != 0 && part.mesh.faces.iter().any(|f| f.face_id == anchor.face_id) {
        return Some(anchor.face_id);
    }
    if anchor.kind != MateAnchorKind::CircularEdgeCenter {
        return None;
    }
    let mesh = &part.mesh;
    let e = mesh.edges.iter().find(|e| e.edge_id == anchor.edge_id && e.local_edge_index == anchor.local_edge_index)?;
    let eg = edge_geom(e)?;
    if eg.surface != SIG_CIRCLE {
        return None;
    }
    let tol = 0.05 + 1e-4 * part_diag(mesh);
    let verts = face_vertex_map(mesh);
    mesh.faces
        .iter()
        .filter_map(|f| face_geom(mesh, &verts, f.face_id).map(|g| (f.face_id, g)))
        .filter(|(_, g)| g.surface == SIG_CYLINDER && (g.radius - eg.radius).abs() <= tol.max(0.01 * eg.radius))
        .map(|(fid, g)| {
            let v = eg.center - g.axis_o;
            (fid, (v - g.dir * v.dot(g.dir)).length())
        })
        .filter(|(_, d)| *d <= tol)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(fid, _)| fid)
}

fn find_edge(part: &PartBody, edge_id: EdgeId, local_edge_index: u32) -> Option<&EdgePolyline> {
    part.mesh.edges.iter().find(|e| e.edge_id == edge_id && e.local_edge_index == local_edge_index)
}

/// Canonical frame (part-local; origin = circle center, z = canonical circle normal) and
/// signature (`SIG_CIRCLE`, radius, length) of circular edge `(edge_id, local_edge_index)` of
/// `part`. None for any other edge.
pub fn circular_edge_frame_and_signature(
    part: &PartBody,
    edge_id: EdgeId,
    local_edge_index: u32,
) -> Option<(MateFrame, MateAnchorSignature)> {
    let g = edge_geom(find_edge(part, edge_id, local_edge_index)?)?;
    if g.surface != SIG_CIRCLE {
        return None;
    }
    let z = g.dir.normalize_or_zero();
    if z.length_squared() < 0.5 || !g.center.is_finite() {
        return None;
    }
    let x = canonical_in_plane_x(z);
    let sig = MateAnchorSignature {
        surface: SIG_CIRCLE,
        ref_point_mm: g.center.to_array(),
        dir: z.to_array(),
        radius_mm: g.radius,
        size: g.length,
    };
    Some((MateFrame::new(g.center.to_array(), z.to_array(), x.to_array()), sig))
}

/// Two circular edges are "the same kind" for replication: both circles with the same radius
/// (0.5 % / 0.01 mm). Pre-filter replicate edge candidates on the client with this function.
pub fn edge_signatures_match(a: &MateAnchorSignature, b: &MateAnchorSignature) -> bool {
    a.surface == SIG_CIRCLE
        && b.surface == SIG_CIRCLE
        && (a.radius_mm - b.radius_mm).abs() <= 0.01f64.max(0.005 * a.radius_mm.abs().max(b.radius_mm.abs()))
}

/// `CircularEdgeCenter` anchor on circular edge `(edge_id, local_edge_index)` of `part` with
/// `fallback` as its last frame. None for any other edge.
pub fn circular_edge_anchor(part: &PartBody, edge_id: EdgeId, local_edge_index: u32, fallback: MateFrame) -> Option<MateAnchor> {
    let (_, signature) = circular_edge_frame_and_signature(part, edge_id, local_edge_index)?;
    Some(MateAnchor {
        part_id: part.part_id,
        kind: MateAnchorKind::CircularEdgeCenter,
        face_id: 0,
        edge_id,
        local_edge_index,
        param: [0.0; 2],
        fallback,
        signature,
    })
}

/// The hole (cylinder face) a circular edge stands for: the cylinder face whose axis passes
/// through the circle center with the same radius (see [`anchor_face`]). None for a bare edge.
pub fn hole_face_of_edge(part: &PartBody, edge_id: EdgeId, local_edge_index: u32) -> Option<FaceId> {
    let anchor = MateAnchor {
        part_id: part.part_id,
        kind: MateAnchorKind::CircularEdgeCenter,
        face_id: 0,
        edge_id,
        local_edge_index,
        param: [0.0; 2],
        fallback: MateFrame::default(),
        signature: MateAnchorSignature::default(),
    };
    anchor_face(part, &anchor)
}

/// Target-side circular EDGE of a replicate seed mate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplicateSeedEdge {
    pub edge_id: EdgeId,
    pub local_edge_index: u32,
    /// Canonical edge frame (see [`circular_edge_frame_and_signature`]).
    pub frame: MateFrame,
    pub sig: MateAnchorSignature,
}

/// The circular edge a replicate seed is mated to: the connector `anchor` (else one inferred
/// from `frame`) when it is a `CircularEdgeCenter` anchor on a circular edge of `part`. None
/// otherwise (the seed is on a face). Shared by the server handler and the client pre-filter.
pub fn replicate_seed_edge(part: &PartBody, frame: &MateFrame, anchor: Option<&MateAnchor>) -> Option<ReplicateSeedEdge> {
    let anchor = match anchor {
        Some(a) => a.clone(),
        None => infer_mate_anchor(part, frame, None)?,
    };
    if anchor.kind != MateAnchorKind::CircularEdgeCenter {
        return None;
    }
    let (frame, sig) = circular_edge_frame_and_signature(part, anchor.edge_id, anchor.local_edge_index)?;
    Some(ReplicateSeedEdge { edge_id: anchor.edge_id, local_edge_index: anchor.local_edge_index, frame, sig })
}

/// How a replicate EDGE target is placed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReplicateEdgeTarget {
    /// Edge to edge (the seed is on a circular edge): the target edge's canonical frame and
    /// signature. Works for bare circular edges (holes without a cylinder face).
    Edge(MateFrame, MateAnchorSignature),
    /// The seed is on a face: the edge stands for its hole face, placed like a face target.
    HoleFace(FaceId),
}

/// Whether circular edge `(edge_id, local_edge_index)` of `part` can receive a replica, and
/// how. `seed_edge` / `seed_face` are the signatures of the seed's circular edge / face (either
/// may be missing). With a seed edge the target must be a circle of the same radius
/// ([`edge_signatures_match`]); with only a seed face the edge must stand for a hole face
/// matching it ([`face_signatures_match`]). The error is the skip reason.
pub fn replicate_edge_target(
    part: &PartBody,
    edge_id: EdgeId,
    local_edge_index: u32,
    seed_edge: Option<&MateAnchorSignature>,
    seed_face: Option<&MateAnchorSignature>,
) -> Result<ReplicateEdgeTarget, &'static str> {
    if let Some(seed) = seed_edge {
        let (frame, sig) = circular_edge_frame_and_signature(part, edge_id, local_edge_index).ok_or("not a circular edge")?;
        if !edge_signatures_match(seed, &sig) {
            return Err("edge differs from the seed edge (radius)");
        }
        return Ok(ReplicateEdgeTarget::Edge(frame, sig));
    }
    let seed = seed_face.ok_or("the seed mate has no target face or edge")?;
    let fid = hole_face_of_edge(part, edge_id, local_edge_index).ok_or("edge is not the rim of a hole matching the seed face")?;
    if !replicate_target_matches(part, fid, seed) {
        return Err("face differs from the seed face (type or size)");
    }
    Ok(ReplicateEdgeTarget::HoleFace(fid))
}

/// Express `frame` (relative to face frame `from_face`) relative to `to_face` instead: the same
/// placement on another face of the same kind.
pub fn transfer_frame(frame: &MateFrame, from_face: &MateFrame, to_face: &MateFrame) -> MateFrame {
    let (fx, fy, fz) = from_face.orthonormal_basis();
    let (tx, ty, tz) = to_face.orthonormal_basis();
    let fo = DVec3::from_array(from_face.origin_local_mm);
    let to = DVec3::from_array(to_face.origin_local_mm);
    let local = |v: DVec3| DVec3::new(v.dot(fx), v.dot(fy), v.dot(fz));
    let world = |l: DVec3| tx * l.x + ty * l.y + tz * l.z;
    let (x, _y, z) = frame.orthonormal_basis();
    let o = DVec3::from_array(frame.origin_local_mm);
    MateFrame::new((to + world(local(o - fo))).to_array(), world(local(z)).to_array(), world(local(x)).to_array())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{EdgePolyline, FaceDescriptor};

    /// Box [0,w]x[0,d]x[0,h] with a vertical hole (radius r) at (hx, hy): enough topology for
    /// anchor tests (top/bottom planes, a cylinder face, the top circular edge).
    fn plate(w: f64, d: f64, h: f64, hole: Option<(f64, f64, f64)>) -> PartBody {
        let mut mesh = BRepSceneMesh::default();
        let add_face = |mesh: &mut BRepSceneMesh, fid: u32, kind: FaceSurfaceKind, pts: &[[f64; 3]], n: [f64; 3]| {
            mesh.faces.push(FaceDescriptor { face_id: fid, kind, area_mm2: 1.0 });
            for p in pts {
                mesh.positions_mm.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                mesh.normals.push([n[0] as f32, n[1] as f32, n[2] as f32]);
                mesh.vertex_face_ids.push(fid);
            }
        };
        add_face(&mut mesh, 1, FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: -DVec3::Z }, &[[0.0, 0.0, 0.0], [w, 0.0, 0.0], [w, d, 0.0], [0.0, d, 0.0]], [0.0, 0.0, -1.0]);
        add_face(&mut mesh, 2, FaceSurfaceKind::Plane { origin: DVec3::new(0.0, 0.0, h), normal: DVec3::Z }, &[[0.0, 0.0, h], [w, 0.0, h], [w, d, h], [0.0, d, h]], [0.0, 0.0, 1.0]);
        if let Some((hx, hy, r)) = hole {
            let ring = |z: f64| -> Vec<[f64; 3]> {
                (0..=24).map(|i| {
                    let a = i as f64 / 24.0 * std::f64::consts::TAU;
                    [hx + r * a.cos(), hy + r * a.sin(), z]
                }).collect()
            };
            let mut pts = ring(0.0);
            pts.extend(ring(h));
            add_face(&mut mesh, 3, FaceSurfaceKind::Cylinder { axis_origin: DVec3::new(hx, hy, 0.0), axis_dir: DVec3::Z, radius_mm: r }, &pts, [1.0, 0.0, 0.0]);
            mesh.edges.push(EdgePolyline {
                edge_id: 1,
                part_id: 1,
                local_edge_index: 1,
                points_mm: ring(h).iter().map(|p| [p[0] as f32, p[1] as f32, p[2] as f32]).collect(),
            });
        }
        mesh.edges.push(EdgePolyline { edge_id: 2, part_id: 1, local_edge_index: 2, points_mm: vec![[0.0, 0.0, h as f32], [w as f32, 0.0, h as f32]] });
        PartBody {
            part_id: 1,
            name: "Plate".into(),
            color_rgba: [1.0; 4],
            visible: true,
            mesh: mesh.into(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: vec![],
            info: Default::default(),
        }
    }

    fn resolved(r: AnchorResolution) -> (MateFrame, MateAnchor) {
        match r {
            AnchorResolution::Resolved(f, a) => (f, a),
            AnchorResolution::Dangling(m) => panic!("dangling: {m}"),
        }
    }

    #[test]
    fn hole_center_follows_thickness_and_position_change() {
        let p0 = plate(100.0, 50.0, 5.0, Some((30.0, 20.0, 4.0)));
        let frame = MateFrame::new([30.0, 20.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let a = infer_mate_anchor(&p0, &frame, None).expect("anchor");
        assert_eq!(a.kind, MateAnchorKind::CircularEdgeCenter);
        let p1 = plate(100.0, 50.0, 12.0, Some((42.0, 20.0, 4.0)));
        let (f, a2) = resolved(resolve_mate_anchor(&p1, &a));
        assert!((DVec3::from_array(f.origin_local_mm) - DVec3::new(42.0, 20.0, 12.0)).length() < 1e-4, "{f:?}");
        assert!((DVec3::from_array(f.z_axis_local) - DVec3::Z).length() < 1e-9);
        assert!((DVec3::from_array(f.x_axis_local) - DVec3::X).length() < 1e-9);
        assert_eq!(a2.fallback, f);
    }

    #[test]
    fn cylinder_axis_and_planar_point_resolve() {
        let p0 = plate(100.0, 50.0, 10.0, Some((30.0, 20.0, 4.0)));
        // Mid-axis point of the hole (no circular edge matches at z = 5).
        let mid = MateFrame::new([30.0, 20.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let a = infer_mate_anchor(&p0, &mid, None).expect("anchor");
        assert_eq!(a.kind, MateAnchorKind::CylinderAxis);
        // Top face point at (75%, 50%).
        let pt = MateFrame::new([75.0, 25.0, 10.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]);
        let b = infer_mate_anchor(&p0, &pt, None).expect("anchor");
        assert_eq!(b.kind, MateAnchorKind::PlanarFacePoint);

        let p1 = plate(200.0, 50.0, 20.0, Some((30.0, 20.0, 4.0)));
        let (fa, _) = resolved(resolve_mate_anchor(&p1, &a));
        assert!((DVec3::from_array(fa.origin_local_mm) - DVec3::new(30.0, 20.0, 10.0)).length() < 1e-4, "{fa:?}");
        let (fb, _) = resolved(resolve_mate_anchor(&p1, &b));
        assert!((DVec3::from_array(fb.origin_local_mm) - DVec3::new(150.0, 25.0, 20.0)).length() < 1e-4, "{fb:?}");
        assert!((DVec3::from_array(fb.x_axis_local) - DVec3::Y).length() < 1e-9, "x kept");
    }

    /// Plate whose holes are only circular EDGES (no cylinder faces): a seed on one rim
    /// accepts rims of the same radius, refuses other radii / straight edges, and the target
    /// anchor resolves to the target circle center.
    #[test]
    fn bare_circular_edges_are_replicate_targets() {
        let mut part = plate(100.0, 50.0, 5.0, None);
        let rim = |id: u32, cx: f64, cy: f64, r: f64| EdgePolyline {
            edge_id: id,
            part_id: 1,
            local_edge_index: id + 10,
            points_mm: (0..=24)
                .map(|i| {
                    let a = i as f64 / 24.0 * std::f64::consts::TAU;
                    [(cx + r * a.cos()) as f32, (cy + r * a.sin()) as f32, 5.0]
                })
                .collect(),
        };
        let mut mesh = BRepSceneMesh::clone(&part.mesh);
        mesh.edges.extend([rim(5, 20.0, 20.0, 3.0), rim(6, 60.0, 20.0, 3.0), rim(7, 80.0, 20.0, 1.5)]);
        part.mesh = mesh.into();

        let frame = MateFrame::new([20.0, 20.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        assert!(replicate_seed_face(&part, &frame, None).is_err(), "no hole face to anchor on");
        let seed = replicate_seed_edge(&part, &frame, None).expect("seed on the rim");
        assert_eq!((seed.edge_id, seed.local_edge_index, seed.sig.surface), (5, 15, SIG_CIRCLE));
        assert!((seed.sig.radius_mm - 3.0).abs() < 1e-3);

        let t = replicate_edge_target(&part, 6, 16, Some(&seed.sig), None).expect("same radius");
        let ReplicateEdgeTarget::Edge(tf, _) = t else { panic!("edge placement") };
        assert!((DVec3::from_array(tf.origin_local_mm) - DVec3::new(60.0, 20.0, 5.0)).length() < 1e-3);
        assert_eq!(replicate_edge_target(&part, 7, 17, Some(&seed.sig), None), Err("edge differs from the seed edge (radius)"));
        assert_eq!(replicate_edge_target(&part, 2, 2, Some(&seed.sig), None), Err("not a circular edge"));
        assert!(replicate_edge_target(&part, 6, 16, None, None).is_err());

        let guess = transfer_frame(&frame, &seed.frame, &tf);
        let a = circular_edge_anchor(&part, 6, 16, guess).expect("anchor");
        let (f, a2) = resolved(resolve_mate_anchor(&part, &a));
        assert_eq!((a2.kind, a2.edge_id), (MateAnchorKind::CircularEdgeCenter, 6));
        assert!((DVec3::from_array(f.origin_local_mm) - DVec3::new(60.0, 20.0, 5.0)).length() < 1e-3, "{f:?}");
    }

    /// A face seed (hole cylinder) maps a rim edge target to its hole face.
    #[test]
    fn rim_edge_stands_for_its_hole_with_a_face_seed() {
        let part = plate(100.0, 50.0, 5.0, Some((30.0, 20.0, 4.0)));
        let mid = MateFrame::new([30.0, 20.0, 2.5], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let (_, _, face_sig) = replicate_seed_face(&part, &mid, None).expect("seed face");
        assert!(replicate_seed_edge(&part, &mid, None).is_none(), "mid-axis seed is not on an edge");
        assert_eq!(replicate_edge_target(&part, 1, 1, None, Some(&face_sig)), Ok(ReplicateEdgeTarget::HoleFace(3)));
        assert_eq!(hole_face_of_edge(&part, 1, 1), Some(3));
        assert!(replicate_edge_target(&part, 2, 2, None, Some(&face_sig)).is_err(), "straight edge");
    }

    #[test]
    fn deleted_hole_is_dangling() {
        let p0 = plate(100.0, 50.0, 5.0, Some((30.0, 20.0, 4.0)));
        let frame = MateFrame::new([30.0, 20.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let a = infer_mate_anchor(&p0, &frame, None).unwrap();
        let p1 = plate(100.0, 50.0, 5.0, None);
        assert!(matches!(resolve_mate_anchor(&p1, &a), AnchorResolution::Dangling(_)));
    }
}
