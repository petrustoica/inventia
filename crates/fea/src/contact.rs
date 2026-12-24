//! Contacts between bodies: automatic detection of touching faces and node-to-surface
//! ties for bonded, no-separation and separating frictionless contacts.

use std::collections::{BTreeSet, HashMap};

use crate::FeaError;
use crate::element::tri_shape;
use crate::geom::{V3, bary_point, closest_on_triangle, dist, dist2, dot, normalized, tri_normal};
use crate::mesh::{BoundaryFace, ElementOrder, TetMesh};
use crate::solver::{FaceRef, Layout, Row, StaticModel, face_normal};
use crate::surface::SurfaceMesh;

/// How two touching bodies interact (mirrors `SimContactKind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ContactKind {
    /// Glued: no relative motion.
    #[default]
    Bonded,
    /// Frictionless, no separation: the faces stay in contact but slide tangentially.
    NoSeparation,
    /// Frictionless and separating: the faces slide tangentially, carry compression only and
    /// lift off under tension (nonlinear: solved by an active-set iteration).
    Frictionless,
}

/// A contact between faces of two different bodies (all `faces_a` on one body, all `faces_b`
/// on another).
#[derive(Clone, Debug, PartialEq)]
pub struct Contact {
    pub kind: ContactKind,
    pub faces_a: Vec<FaceRef>,
    pub faces_b: Vec<FaceRef>,
}

/// A pair of touching faces found by [`detect_contacts`] (`body_a < body_b`, indices into the
/// slice passed in).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DetectedContact {
    pub body_a: usize,
    pub face_a: u64,
    pub body_b: usize,
    pub face_b: u64,
}

/// Facing normals must be anti-parallel within about 18 degrees.
const FACING: f64 = -0.95;

/// Finds pairs of faces of different bodies that touch: opposed normals and some part of one
/// face within `tolerance_mm` of the other. Works on the surface triangulations (before
/// meshing), all in one coordinate system.
pub fn detect_contacts(bodies: &[SurfaceMesh], tolerance_mm: f64) -> Vec<DetectedContact> {
    let tol = tolerance_mm.max(0.0);
    let mut out = BTreeSet::new();
    let bounds: Vec<(V3, V3)> = bodies.iter().map(|b| b.bounds()).collect();
    for i in 0..bodies.len() {
        for j in i + 1..bodies.len() {
            let (lo_i, hi_i) = bounds[i];
            let (lo_j, hi_j) = bounds[j];
            if (0..3).any(|k| lo_i[k] > hi_j[k] + tol || lo_j[k] > hi_i[k] + tol) {
                continue;
            }
            for (fa, fb) in touching_faces(&bodies[i], &bodies[j], tol) {
                out.insert(DetectedContact { body_a: i, face_a: fa, body_b: j, face_b: fb });
            }
            for (fb, fa) in touching_faces(&bodies[j], &bodies[i], tol) {
                out.insert(DetectedContact { body_a: i, face_a: fa, body_b: j, face_b: fb });
            }
        }
    }
    out.into_iter().collect()
}

/// Samples the triangles of `x` and returns `(x face, y face)` for every face pair with a sample
/// within `tol` of a facing triangle of `y`.
fn touching_faces(x: &SurfaceMesh, y: &SurfaceMesh, tol: f64) -> BTreeSet<(u64, u64)> {
    let (lo, hi) = y.bounds();
    let diag = dist(lo, hi).max(1e-9);
    let mean_edge = {
        let mut s = 0.0;
        for t in &y.triangles {
            s += dist(y.positions[t[0] as usize], y.positions[t[1] as usize]);
        }
        s / y.triangles.len().max(1) as f64
    };
    let cell = mean_edge.max(diag / 64.0).max(tol);
    let key = |p: V3| [(p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64, (p[2] / cell).floor() as i64];
    let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
    let ny: Vec<V3> = y.triangles.iter().map(|t| normalized(tri_normal(y.positions[t[0] as usize], y.positions[t[1] as usize], y.positions[t[2] as usize]))).collect();
    for (i, t) in y.triangles.iter().enumerate() {
        let [a, b, c] = t.map(|k| y.positions[k as usize]);
        let lo = [a[0].min(b[0]).min(c[0]) - tol, a[1].min(b[1]).min(c[1]) - tol, a[2].min(b[2]).min(c[2]) - tol];
        let hi = [a[0].max(b[0]).max(c[0]) + tol, a[1].max(b[1]).max(c[1]) + tol, a[2].max(b[2]).max(c[2]) + tol];
        let (k0, k1) = (key(lo), key(hi));
        for gx in k0[0]..=k1[0] {
            for gy in k0[1]..=k1[1] {
                for gz in k0[2]..=k1[2] {
                    grid.entry([gx, gy, gz]).or_default().push(i as u32);
                }
            }
        }
    }
    let resolution = diag / 40.0;
    let mut found = BTreeSet::new();
    for (ti, t) in x.triangles.iter().enumerate() {
        let [a, b, c] = t.map(|k| x.positions[k as usize]);
        let nx = normalized(tri_normal(a, b, c));
        let longest = dist(a, b).max(dist(b, c)).max(dist(c, a));
        let n = ((longest / resolution).ceil() as usize).clamp(1, 16);
        for i in 0..=n {
            for j in 0..=n - i {
                let w = [i as f64 / n as f64, j as f64 / n as f64, (n - i - j) as f64 / n as f64];
                // Pull samples slightly inside so edge samples do not belong to two faces.
                let w = [0.98 * w[0] + 0.02 / 3.0, 0.98 * w[1] + 0.02 / 3.0, 0.98 * w[2] + 0.02 / 3.0];
                let p = bary_point(w, a, b, c);
                let Some(list) = grid.get(&key(p)) else { continue };
                for &k in list {
                    let k = k as usize;
                    if dot(nx, ny[k]) > FACING {
                        continue;
                    }
                    let tk = y.triangles[k];
                    let [ya, yb, yc] = tk.map(|q| y.positions[q as usize]);
                    let q = bary_point(closest_on_triangle(p, ya, yb, yc), ya, yb, yc);
                    if dist2(p, q) <= tol * tol {
                        found.insert((x.face_ids[ti], y.face_ids[k]));
                    }
                }
            }
        }
    }
    found
}

/// The single body of a contact side.
fn side_body(model: &StaticModel, faces: &[FaceRef], what: &str) -> Result<usize, FeaError> {
    let Some(first) = faces.first() else { return Err(FeaError::InvalidInput(format!("{what} has no faces"))) };
    if faces.iter().any(|f| f.body != first.body) {
        return Err(FeaError::InvalidInput(format!("{what}: all faces of a contact side must be on one body")));
    }
    let Some(body) = model.bodies.get(first.body) else {
        return Err(FeaError::InvalidInput(format!("{what}: body {} does not exist", first.body)));
    };
    for f in faces {
        if !body.mesh.boundary.iter().any(|b| b.face_id == f.face_id) {
            return Err(FeaError::InvalidInput(format!("{what}: face {} is not on the boundary of body {}", f.face_id, f.body)));
        }
    }
    Ok(first.body)
}

/// Tie rows of every contact: each node of the finer side (slave) is tied to the closest point
/// of the other side's faces (master), interpolated with the master face's shape functions.
pub(crate) fn contact_rows(model: &StaticModel, layout: &Layout, rows: &mut Vec<Row>) -> Result<(), FeaError> {
    for (ci, c) in model.contacts.iter().enumerate() {
        let what = format!("contact {ci}");
        let ba = side_body(model, &c.faces_a, &what)?;
        let bb = side_body(model, &c.faces_b, &what)?;
        if ba == bb {
            return Err(FeaError::InvalidInput(format!("{what}: both sides are on the same body")));
        }
        let side = |b: usize, faces: &[FaceRef]| -> Vec<&BoundaryFace> {
            let ids: BTreeSet<u64> = faces.iter().map(|f| f.face_id).collect();
            model.bodies[b].mesh.boundary.iter().filter(|f| ids.contains(&f.face_id)).collect()
        };
        let fa = side(ba, &c.faces_a);
        let fb = side(bb, &c.faces_b);
        let nodes = |faces: &[&BoundaryFace]| faces.iter().flat_map(|f| f.nodes()).collect::<BTreeSet<u32>>();
        let (na, nb) = (nodes(&fa), nodes(&fb));
        let (slave_body, slave_nodes, master_body, master_faces) = if na.len() >= nb.len() { (ba, na, bb, fb) } else { (bb, nb, ba, fa) };
        let master: &TetMesh = &model.bodies[master_body].mesh;
        let slave: &TetMesh = &model.bodies[slave_body].mesh;
        let tol = model.contact_tolerance_mm.max(0.02 * master.element_size_mm);
        let quadratic = master.order == ElementOrder::Quadratic;
        // Bucket the master faces.
        let cell = master.element_size_mm.max(1e-9);
        let key = |p: V3| [(p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64, (p[2] / cell).floor() as i64];
        let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
        for (i, f) in master_faces.iter().enumerate() {
            let [a, b, c3] = f.corners.map(|k| master.nodes[k as usize]);
            let lo = [a[0].min(b[0]).min(c3[0]) - tol, a[1].min(b[1]).min(c3[1]) - tol, a[2].min(b[2]).min(c3[2]) - tol];
            let hi = [a[0].max(b[0]).max(c3[0]) + tol, a[1].max(b[1]).max(c3[1]) + tol, a[2].max(b[2]).max(c3[2]) + tol];
            let (k0, k1) = (key(lo), key(hi));
            for x in k0[0]..=k1[0] {
                for y in k0[1]..=k1[1] {
                    for z in k0[2]..=k1[2] {
                        grid.entry([x, y, z]).or_default().push(i);
                    }
                }
            }
        }
        let mut tied = 0;
        for s in slave_nodes {
            let p = slave.nodes[s as usize];
            let Some(list) = grid.get(&key(p)) else { continue };
            let mut best: Option<(f64, usize, [f64; 3])> = None;
            for &i in list {
                let [a, b, c3] = master_faces[i].corners.map(|k| master.nodes[k as usize]);
                let w = closest_on_triangle(p, a, b, c3);
                let d = dist(p, bary_point(w, a, b, c3));
                if best.is_none_or(|(bd, _, _)| d < bd) {
                    best = Some((d, i, w));
                }
            }
            let Some((d, i, w)) = best else { continue };
            if d > tol {
                continue;
            }
            let f = master_faces[i];
            let shape = tri_shape(w, quadratic);
            let gs = layout.offsets[slave_body] + s as usize;
            let gm: Vec<usize> = f.nodes().iter().map(|&n| layout.offsets[master_body] + n as usize).collect();
            match c.kind {
                ContactKind::Bonded => {
                    for k in 0..3 {
                        let mut terms = vec![(3 * gs + k, 1.0)];
                        terms.extend(gm.iter().zip(&shape).filter(|(_, n)| **n != 0.0).map(|(&g, &n)| (3 * g + k, -n)));
                        rows.push(Row { terms, rhs: 0.0, unilateral: false });
                    }
                }
                ContactKind::NoSeparation | ContactKind::Frictionless => {
                    let n = face_normal(master, f);
                    let mut terms: Vec<(usize, f64)> = (0..3).map(|k| (3 * gs + k, n[k])).collect();
                    for (&g, &nv) in gm.iter().zip(&shape) {
                        if nv != 0.0 {
                            terms.extend((0..3).map(|k| (3 * g + k, -nv * n[k])));
                        }
                    }
                    rows.push(Row { terms, rhs: 0.0, unilateral: c.kind == ContactKind::Frictionless });
                }
            }
            tied += 1;
        }
        if tied == 0 {
            return Err(FeaError::InvalidInput(format!("{what}: the faces do not touch (no node within {tol} mm)")));
        }
    }
    Ok(())
}
