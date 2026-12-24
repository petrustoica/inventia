//! Input to the mesher: a closed surface triangulation of one body with B-Rep face ids.

use std::collections::{BTreeMap, HashMap};

use crate::FeaError;
use crate::geom::{V3, add, cross, dist, dist2, dot, norm, normalized, scale, sub, tri_normal};

/// The exact geometry of a B-Rep face (mm, radians), used to put the boundary nodes of curved
/// faces on the real surface instead of the tessellation facets. Directions need not be unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FaceSurface {
    Plane { origin: [f64; 3], normal: [f64; 3] },
    Cylinder { origin: [f64; 3], axis: [f64; 3], radius_mm: f64 },
    /// One nappe of a cone: points `apex + t (cos a axis + sin a radial)`, `t >= 0`.
    Cone { apex: [f64; 3], axis: [f64; 3], half_angle_rad: f64 },
    Sphere { center: [f64; 3], radius_mm: f64 },
    /// Ring of radius `major_radius_mm` around `axis` through `center`, tube `minor_radius_mm`.
    Torus { center: [f64; 3], axis: [f64; 3], major_radius_mm: f64, minor_radius_mm: f64 },
}

/// Splits `d` into its component along unit `a` and the unit radial direction (`None` on the
/// axis).
fn axial_radial(d: V3, a: V3) -> (f64, Option<V3>) {
    let z = dot(d, a);
    let rv = sub(d, scale(a, z));
    let r = norm(rv);
    (z, (r > 1e-12 * (1.0 + norm(d))).then(|| scale(rv, 1.0 / r)))
}

impl FaceSurface {
    /// The closest point of the surface to `p` (points on an axis or at a centre, where the
    /// closest point is not unique, are returned unchanged).
    pub fn project(&self, p: [f64; 3]) -> [f64; 3] {
        match *self {
            FaceSurface::Plane { origin, normal } => {
                let n = normalized(normal);
                sub(p, scale(n, dot(sub(p, origin), n)))
            }
            FaceSurface::Cylinder { origin, axis, radius_mm } => {
                let a = normalized(axis);
                match axial_radial(sub(p, origin), a) {
                    (z, Some(e)) => add(add(origin, scale(a, z)), scale(e, radius_mm)),
                    (_, None) => p,
                }
            }
            FaceSurface::Cone { apex, axis, half_angle_rad } => {
                let a = normalized(axis);
                let d = sub(p, apex);
                match axial_radial(d, a) {
                    (_, Some(e)) => {
                        let g = add(scale(a, half_angle_rad.cos()), scale(e, half_angle_rad.sin()));
                        add(apex, scale(g, dot(d, g).max(0.0)))
                    }
                    (_, None) => p,
                }
            }
            FaceSurface::Sphere { center, radius_mm } => {
                let d = sub(p, center);
                let l = norm(d);
                if l > 0.0 { add(center, scale(d, radius_mm / l)) } else { p }
            }
            FaceSurface::Torus { center, axis, major_radius_mm, minor_radius_mm } => {
                let a = normalized(axis);
                let Some(e) = axial_radial(sub(p, center), a).1 else { return p };
                let ring = add(center, scale(e, major_radius_mm));
                let d = sub(p, ring);
                let l = norm(d);
                if l > 0.0 { add(ring, scale(d, minor_radius_mm / l)) } else { p }
            }
        }
    }

    /// Distance from `p` to the surface, mm.
    pub fn distance(&self, p: [f64; 3]) -> f64 {
        dist(p, self.project(p))
    }

    /// The surface moved by `x -> rotation x + translation` (`rotation` row-major, orthonormal).
    pub fn transformed(&self, rotation: [[f64; 3]; 3], translation: [f64; 3]) -> FaceSurface {
        let rot = |v: V3| [dot(rotation[0], v), dot(rotation[1], v), dot(rotation[2], v)];
        let pt = |v: V3| add(rot(v), translation);
        match *self {
            FaceSurface::Plane { origin, normal } => FaceSurface::Plane { origin: pt(origin), normal: rot(normal) },
            FaceSurface::Cylinder { origin, axis, radius_mm } => FaceSurface::Cylinder { origin: pt(origin), axis: rot(axis), radius_mm },
            FaceSurface::Cone { apex, axis, half_angle_rad } => FaceSurface::Cone { apex: pt(apex), axis: rot(axis), half_angle_rad },
            FaceSurface::Sphere { center, radius_mm } => FaceSurface::Sphere { center: pt(center), radius_mm },
            FaceSurface::Torus { center, axis, major_radius_mm, minor_radius_mm } => {
                FaceSurface::Torus { center: pt(center), axis: rot(axis), major_radius_mm, minor_radius_mm }
            }
        }
    }
}

/// A closed, outward-oriented triangulation of one solid body (mm). Every triangle carries the
/// id of the B-Rep face it lies on (the kernel's `FaceId` value), so fixtures and loads placed
/// on faces can find their mesh nodes.
///
/// Vertices may be duplicated per face (as a tessellator emits them): the mesher welds
/// coincident positions first. After welding every edge must be shared by exactly two
/// triangles with opposite directions (closed 2-manifold, consistently oriented).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurfaceMesh {
    pub positions: Vec<[f64; 3]>,
    /// Counter-clockwise seen from outside the body.
    pub triangles: Vec<[u32; 3]>,
    /// One per triangle.
    pub face_ids: Vec<u64>,
    /// Exact surfaces of (some of) the faces. The mesher puts the boundary nodes of these faces
    /// on them (curved quadratic elements); faces without one keep the facets.
    pub face_surfaces: BTreeMap<u64, FaceSurface>,
}

impl SurfaceMesh {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a triangle with its own three vertices (welded later by the mesher).
    pub fn push_triangle(&mut self, corners: [[f64; 3]; 3], face_id: u64) {
        let base = self.positions.len() as u32;
        self.positions.extend_from_slice(&corners);
        self.triangles.push([base, base + 1, base + 2]);
        self.face_ids.push(face_id);
    }

    /// Appends another surface (e.g. another face's triangles).
    pub fn append(&mut self, other: &SurfaceMesh) {
        let base = self.positions.len() as u32;
        self.positions.extend_from_slice(&other.positions);
        self.triangles.extend(other.triangles.iter().map(|t| [t[0] + base, t[1] + base, t[2] + base]));
        self.face_ids.extend_from_slice(&other.face_ids);
        self.face_surfaces.extend(other.face_surfaces.iter().map(|(k, v)| (*k, *v)));
    }

    /// Enclosed volume, mm^3 (positive for an outward-oriented closed surface).
    pub fn volume(&self) -> f64 {
        self.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| self.positions[i as usize]);
                dot(a, cross(b, c)) / 6.0
            })
            .sum()
    }

    /// Area of the triangles tagged `face_id`, mm^2.
    pub fn face_area(&self, face_id: u64) -> f64 {
        self.triangles
            .iter()
            .zip(&self.face_ids)
            .filter(|(_, f)| **f == face_id)
            .map(|(t, _)| {
                let [a, b, c] = t.map(|i| self.positions[i as usize]);
                0.5 * dot(tri_normal(a, b, c), tri_normal(a, b, c)).sqrt()
            })
            .sum()
    }

    /// Axis-aligned bounds `(min, max)`; zeros when empty.
    pub fn bounds(&self) -> ([f64; 3], [f64; 3]) {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for t in &self.triangles {
            for &i in t {
                let p = self.positions[i as usize];
                for k in 0..3 {
                    lo[k] = lo[k].min(p[k]);
                    hi[k] = hi[k].max(p[k]);
                }
            }
        }
        if lo[0] > hi[0] { ([0.0; 3], [0.0; 3]) } else { (lo, hi) }
    }

    /// Welds coincident vertices (within `1e-9` of the bounding-box diagonal), drops collapsed
    /// triangles, checks the result is a closed consistently oriented 2-manifold and orients it
    /// outward.
    pub(crate) fn cleaned(&self) -> Result<SurfaceMesh, FeaError> {
        if self.face_ids.len() != self.triangles.len() {
            return Err(FeaError::InvalidSurface("face_ids must have one entry per triangle".into()));
        }
        if self.triangles.iter().flatten().any(|&i| i as usize >= self.positions.len()) {
            return Err(FeaError::InvalidSurface("triangle index out of range".into()));
        }
        if self.positions.iter().flatten().any(|c| !c.is_finite()) {
            return Err(FeaError::InvalidSurface("non-finite vertex position".into()));
        }
        let (lo, hi) = self.bounds();
        let diag = dist2(lo, hi).sqrt();
        if diag <= 0.0 {
            return Err(FeaError::InvalidSurface("empty surface".into()));
        }
        let tol = 1e-9 * diag;
        let cell = tol * 4.0;
        let key = |p: V3| [(p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64, (p[2] / cell).floor() as i64];
        let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        let mut out = SurfaceMesh::new();
        let mut remap = vec![u32::MAX; self.positions.len()];
        for t in &self.triangles {
            for &i in t {
                if remap[i as usize] != u32::MAX {
                    continue;
                }
                let p = self.positions[i as usize];
                let k = key(p);
                let mut found = None;
                'search: for dx in -1..=1 {
                    for dy in -1..=1 {
                        for dz in -1..=1 {
                            if let Some(list) = grid.get(&[k[0] + dx, k[1] + dy, k[2] + dz]) {
                                for &j in list {
                                    if dist2(out.positions[j as usize], p) <= tol * tol {
                                        found = Some(j);
                                        break 'search;
                                    }
                                }
                            }
                        }
                    }
                }
                let j = found.unwrap_or_else(|| {
                    out.positions.push(p);
                    let j = (out.positions.len() - 1) as u32;
                    grid.entry(k).or_default().push(j);
                    j
                });
                remap[i as usize] = j;
            }
        }
        for (t, f) in self.triangles.iter().zip(&self.face_ids) {
            let w = t.map(|i| remap[i as usize]);
            if w[0] == w[1] || w[1] == w[2] || w[2] == w[0] {
                continue;
            }
            out.triangles.push(w);
            out.face_ids.push(*f);
        }
        if out.triangles.len() < 4 {
            return Err(FeaError::InvalidSurface("fewer than 4 triangles".into()));
        }
        let mut edges: HashMap<(u32, u32), i32> = HashMap::new();
        for t in &out.triangles {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                let e = edges.entry((a.min(b), a.max(b))).or_insert(0);
                *e += if a < b { 1 } else { 1 << 8 };
            }
        }
        if let Some(((a, b), _)) = edges.iter().find(|(_, c)| **c != 1 + (1 << 8)) {
            return Err(FeaError::InvalidSurface(format!(
                "surface is not closed and consistently oriented at the edge {:?} - {:?}",
                out.positions[*a as usize], out.positions[*b as usize]
            )));
        }
        if out.volume() < 0.0 {
            for t in &mut out.triangles {
                t.swap(1, 2);
            }
        }
        Ok(out)
    }
}
