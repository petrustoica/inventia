//! Faces and edges of a part as an agent sees them: measured facts plus a reference string that
//! `upsert_feature`, `add_sketch`, `add_mate` and `view` accept.
//!
//! References: face `"<part_id>/<face_id>"`, edge `"<part_id>/<edge_id>/<local_edge_index>"`.

use inventia_math::{DVec3, PlaneFrame3};
use inventia_protocol::scene::FaceSurfaceKind;
use inventia_protocol::{EdgePolyline, EdgeRef, FaceRef, PartBody, SketchPlaneRef};
use serde_json::{Value, json};

/// Most faces / edges listed per part by `get_geometry` (largest / longest first).
pub const MAX_LISTED: usize = 200;

fn v3(p: [f32; 3]) -> DVec3 {
    DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)
}

/// Millimetres rounded to 0.001 (meshes are `f32`; more digits are noise).
pub fn r3(v: DVec3) -> Value {
    json!([r(v.x), r(v.y), r(v.z)])
}

pub fn r(x: f64) -> f64 {
    let y = (x * 1000.0).round() / 1000.0;
    if y == 0.0 { 0.0 } else { y }
}

pub fn face_token(part_id: u32, face_id: u32) -> String {
    format!("{part_id}/{face_id}")
}

pub fn edge_token(part_id: u32, e: &EdgePolyline) -> String {
    format!("{part_id}/{}/{}", e.edge_id, e.local_edge_index)
}

/// A parsed reference string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GeomRef {
    Face { part: u32, face: u32 },
    Edge { part: u32, edge: u32, local: u32 },
}

pub fn parse_ref(s: &str) -> Result<GeomRef, String> {
    let nums: Option<Vec<u32>> = s.split('/').map(|n| n.trim().parse().ok()).collect();
    match nums.as_deref() {
        Some([part, face]) => Ok(GeomRef::Face { part: *part, face: *face }),
        Some([part, edge, local]) => Ok(GeomRef::Edge { part: *part, edge: *edge, local: *local }),
        _ => Err(format!("{s:?} is not a face (\"part/face\") or edge (\"part/edge/n\") reference; take them from get_geometry")),
    }
}

fn part(parts: &[PartBody], id: u32) -> Result<&PartBody, String> {
    parts.iter().find(|p| p.part_id == id).ok_or_else(|| format!("there is no part {id}; get_geometry lists the current parts"))
}

/// Area-weighted centre and average normal of a face's triangles.
fn face_centre(p: &PartBody, face: u32) -> Option<(DVec3, DVec3)> {
    let m = &p.mesh;
    let (mut c, mut n, mut area) = (DVec3::ZERO, DVec3::ZERO, 0.0);
    for t in m.indices.chunks_exact(3) {
        let i = [t[0] as usize, t[1] as usize, t[2] as usize];
        if m.vertex_face_ids.get(i[0]) != Some(&face) {
            continue;
        }
        let (a, b, d) = (v3(m.positions_mm[i[0]]), v3(m.positions_mm[i[1]]), v3(m.positions_mm[i[2]]));
        let cross = (b - a).cross(d - a);
        let w = 0.5 * cross.length();
        c += (a + b + d) / 3.0 * w;
        n += cross;
        area += w;
    }
    (area > 0.0).then(|| (c / area, n.normalize_or_zero()))
}

pub fn face_ref(parts: &[PartBody], part_id: u32, face: u32) -> Result<FaceRef, String> {
    let p = part(parts, part_id)?;
    let missing = || format!("part {part_id} has no face {face}; face ids change when the model does, call get_geometry again");
    let d = p.mesh.faces.iter().find(|f| f.face_id == face).ok_or_else(missing)?;
    let (centroid, average) = face_centre(p, face).ok_or_else(missing)?;
    let normal = match d.kind {
        FaceSurfaceKind::Plane { normal, .. } => normal,
        _ => average,
    };
    Ok(FaceRef { part_id, face_id: face, centroid_mm: centroid.to_array(), normal: normal.to_array() })
}

pub fn find_edge(parts: &[PartBody], part_id: u32, edge: u32, local: u32) -> Result<&EdgePolyline, String> {
    part(parts, part_id)?
        .mesh
        .edges
        .iter()
        .find(|e| e.edge_id == edge && e.local_edge_index == local)
        .ok_or_else(|| format!("part {part_id} has no edge {edge}/{local}; edge ids change when the model does, call get_geometry again"))
}

pub fn edge_ref(parts: &[PartBody], part_id: u32, edge: u32, local: u32) -> Result<EdgeRef, String> {
    let e = find_edge(parts, part_id, edge, local)?;
    Ok(EdgeRef { part_id, edge_id: edge, local_edge_index: local, midpoint_mm: midpoint(e).to_array() })
}

/// Sketch plane on a planar face, with the frame the desktop uses for the same click.
pub fn face_plane(parts: &[PartBody], part_id: u32, face: u32) -> Result<SketchPlaneRef, String> {
    let d = part(parts, part_id)?.mesh.faces.iter().find(|f| f.face_id == face);
    match d.map(|d| &d.kind) {
        Some(FaceSurfaceKind::Plane { origin, normal }) => {
            Ok(SketchPlaneRef::PlanarFace { source_face_id: face, frame: PlaneFrame3::from_origin_normal(*origin, *normal) })
        }
        Some(_) => Err(format!("face {part_id}/{face} is not flat; a sketch plane needs a flat face")),
        None => Err(format!("part {part_id} has no face {face}; call get_geometry again")),
    }
}

fn length(e: &EdgePolyline) -> f64 {
    e.points_mm.windows(2).map(|w| (v3(w[1]) - v3(w[0])).length()).sum()
}

/// Arc-length midpoint (what the desktop stores for a picked edge).
fn midpoint(e: &EdgePolyline) -> DVec3 {
    let half = 0.5 * length(e);
    let mut acc = 0.0;
    for w in e.points_mm.windows(2) {
        let (a, b) = (v3(w[0]), v3(w[1]));
        let l = (b - a).length();
        if l > 0.0 && acc + l >= half {
            return a + (b - a) * ((half - acc) / l);
        }
        acc += l;
    }
    e.points_mm.first().map_or(DVec3::ZERO, |p| v3(*p))
}

/// Centre, radius and axis when every point of the polyline lies on one circle.
fn circle(e: &EdgePolyline) -> Option<(DVec3, f64, DVec3)> {
    let pts: Vec<DVec3> = e.points_mm.iter().map(|p| v3(*p)).collect();
    if pts.len() < 5 {
        return None;
    }
    let (a, b, c) = (pts[0], pts[pts.len() / 3], pts[2 * pts.len() / 3]);
    let (ab, ac) = (b - a, c - a);
    let n = ab.cross(ac);
    if n.length_squared() < 1e-9 {
        return None;
    }
    let o = a + (n.cross(ab) * ac.length_squared() + ac.cross(n) * ab.length_squared()) / (2.0 * n.length_squared());
    let radius = (a - o).length();
    let axis = n.normalize();
    let tol = 0.002 * radius + 1e-3;
    pts.iter().all(|p| ((*p - o).length() - radius).abs() < tol && (*p - o).dot(axis).abs() < tol).then_some((o, radius, axis))
}

/// Which way a round edge looks: out of the flat face it borders, like that face's normal.
/// `None` when no flat face lies in the circle's plane.
pub fn rim_outward(p: &PartBody, e: &EdgePolyline) -> Option<DVec3> {
    let (centre, _, axis) = circle(e)?;
    let on_edge: Vec<DVec3> = e.points_mm.iter().map(|q| v3(*q)).collect();
    p.mesh.faces.iter().find_map(|f| {
        let FaceSurfaceKind::Plane { origin, normal } = f.kind else { return None };
        if normal.dot(axis).abs() < 0.999 || (origin - centre).dot(normal).abs() > 0.02 {
            return None;
        }
        // The face must touch the circle: another face in the same plane says nothing about it.
        let touches = p.mesh.vertex_face_ids.iter().zip(&p.mesh.positions_mm).any(|(id, q)| *id == f.face_id && on_edge.iter().any(|x| (*x - v3(*q)).length() < 0.02));
        touches.then_some(normal)
    })
}

fn describe_edge(p: &PartBody, e: &EdgePolyline) -> Value {
    let part_id = p.part_id;
    let (first, last) = (v3(e.points_mm[0]), v3(e.points_mm[e.points_mm.len() - 1]));
    let mut o = json!({ "edge": edge_token(part_id, e), "length_mm": r(length(e)), "midpoint_mm": r3(midpoint(e)) });
    if let Some((centre, radius, axis)) = circle(e) {
        o["type"] = json!(if (first - last).length() < 1e-3 { "circle" } else { "arc" });
        o["center_mm"] = r3(centre);
        o["radius_mm"] = json!(r(radius));
        o["axis"] = r3(rim_outward(p, e).unwrap_or(axis));
    } else {
        let straight = ((last - first).length() - length(e)).abs() < 1e-3;
        o["type"] = json!(if straight { "line" } else { "curve" });
        o["from_mm"] = r3(first);
        o["to_mm"] = r3(last);
    }
    o
}

fn describe_face(p: &PartBody, f: &inventia_protocol::FaceDescriptor) -> Value {
    let mut o = json!({ "face": face_token(p.part_id, f.face_id), "area_mm2": r(f.area_mm2) });
    if let Some((c, _)) = face_centre(p, f.face_id) {
        o["center_mm"] = r3(c);
    }
    match f.kind {
        FaceSurfaceKind::Plane { normal, .. } => {
            o["type"] = json!("plane");
            o["normal"] = r3(normal);
        }
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
            o["type"] = json!("cylinder");
            o["radius_mm"] = json!(r(radius_mm));
            o["axis"] = r3(axis_dir);
            o["axis_point_mm"] = r3(axis_origin);
        }
        FaceSurfaceKind::Other => o["type"] = json!("curved"),
    }
    o
}

/// Bounding box as `{min_mm, max_mm, size_mm}`.
pub fn bounds(p: &PartBody) -> Value {
    p.mesh.bounds.map_or(Value::Null, |b| {
        let (lo, hi) = (b.min.as_dvec3(), b.max.as_dvec3());
        json!({ "min_mm": r3(lo), "max_mm": r3(hi), "size_mm": r3(hi - lo) })
    })
}

/// Everything `get_geometry` says about one part.
pub fn describe_part(p: &PartBody) -> Value {
    let mut faces: Vec<_> = p.mesh.faces.iter().collect();
    faces.sort_by(|a, b| b.area_mm2.total_cmp(&a.area_mm2));
    let mut edges: Vec<_> = p.mesh.edges.iter().filter(|e| e.points_mm.len() >= 2).collect();
    edges.sort_by(|a, b| length(b).total_cmp(&length(a)));
    json!({
        "part_id": p.part_id,
        "name": p.name,
        "bounds": bounds(p),
        "face_count": faces.len(),
        "edge_count": edges.len(),
        "faces": faces.iter().take(MAX_LISTED).map(|f| describe_face(p, f)).collect::<Vec<_>>(),
        "edges": edges.iter().take(MAX_LISTED).map(|e| describe_edge(p, e)).collect::<Vec<_>>(),
    })
}

/// The same rotation (about x, then y, then z, degrees) written with the smallest numbers:
/// `[180, 180, 180]` is no rotation at all.
pub fn tidy_rotation(d: [f64; 3]) -> [f64; 3] {
    let wrap = |a: f64| {
        let a = r((a + 180.0).rem_euclid(360.0) - 180.0);
        if a == -180.0 { 180.0 } else { a }
    };
    let a = d.map(wrap);
    let b = [wrap(d[0] + 180.0), wrap(180.0 - d[1]), wrap(d[2] + 180.0)];
    let size = |x: &[f64; 3]| x.iter().map(|v| v.abs()).sum::<f64>();
    if size(&b) < size(&a) { b } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rotation_is_written_with_the_smallest_numbers() {
        assert_eq!(tidy_rotation([-180.0, -180.0, 180.0]), [0.0; 3]);
        assert_eq!(tidy_rotation([0.0, 90.0, 0.0]), [0.0, 90.0, 0.0]);
        assert_eq!(tidy_rotation([180.0, 0.0, 0.0]), [180.0, 0.0, 0.0]);
        let m = |d: [f64; 3]| glam::DMat3::from_euler(glam::EulerRot::XYZ, d[0].to_radians(), d[1].to_radians(), d[2].to_radians());
        for d in [[170.0, 160.0, -175.0], [30.0, -100.0, 200.0], [-90.0, 91.0, 10.0]] {
            assert!(m(d).abs_diff_eq(m(tidy_rotation(d)), 1e-4), "{d:?} -> {:?}", tidy_rotation(d));
        }
    }
}
