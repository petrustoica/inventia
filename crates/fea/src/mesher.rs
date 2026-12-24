//! Surface-conforming tetrahedral meshing (see the crate README for the algorithm and its
//! limits).
//!
//! 1. Weld and validate the input surface ([`SurfaceMesh::cleaned`]).
//! 2. Remesh every planar region of the surface to the target size ([`crate::remesh`]).
//! 3. Make every surface triangle Gabriel (its smallest circumsphere holds no other surface
//!    vertex) by conforming bisection, so it is guaranteed to be a face of the 3D Delaunay
//!    tetrahedralization.
//! 4. Fill the inside with a body-centred cubic lattice (non-degenerate Delaunay), dropping
//!    lattice points inside any surface triangle's protecting sphere.
//! 5. Delaunay-tetrahedralize everything, check every surface triangle is present, flood-fill
//!    outside tetrahedra without crossing surface triangles, keep the rest.
//! 6. Delaunay refinement: insert circumcentres of tetrahedra with a large radius-edge ratio
//!    (splitting the surface triangle instead when one would encroach it), re-tetrahedralize.
//! 7. Optimise vertex positions (fixed connectivity) to remove slivers; add mid-edge nodes.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::FeaError;
use crate::delaunay::{FACES, NONE, tetrahedralize};
use crate::geom::{Rng, V3, add, cross, dist, dist2, dot, mid, norm, normalized, scale, sub, tri_circumsphere, tri_normal};
use crate::mesh::{BoundaryFace, ElementOrder, TET_EDGES, TetMesh, tet_quality};
use crate::remesh::remesh;
use crate::surface::{FaceSurface, SurfaceMesh};

/// Local mesh refinement: elements no larger than `element_size_mm` on these faces.
#[derive(Clone, Debug, PartialEq)]
pub struct FaceRefinement {
    pub face_ids: Vec<u64>,
    pub element_size_mm: f64,
}

/// Volume mesh settings.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshSettings {
    /// Target tetrahedron edge length, mm (`None` = automatic from the body size).
    pub element_size_mm: Option<f64>,
    /// Quadratic (10-node) tetrahedra; linear (4-node) when `false`.
    pub quadratic: bool,
    pub refinements: Vec<FaceRefinement>,
}

impl Default for MeshSettings {
    /// Automatic size, quadratic tetrahedra, no refinements.
    fn default() -> Self {
        Self { element_size_mm: None, quadratic: true, refinements: Vec::new() }
    }
}

impl MeshSettings {
    /// Quadratic tetrahedra of the given size.
    pub fn with_size(element_size_mm: f64) -> Self {
        Self { element_size_mm: Some(element_size_mm), ..Self::default() }
    }
}

/// The automatic element size for a body: about 2000 lattice cells in its volume, clamped to
/// 1/60 .. 1/10 of its bounding-box diagonal.
pub fn auto_element_size(surface: &SurfaceMesh) -> f64 {
    let (lo, hi) = surface.bounds();
    let diag = dist(lo, hi);
    let vol = surface.volume().abs();
    (vol / 2000.0).cbrt().clamp(diag / 60.0, diag / 10.0)
}

/// Upper bound on generated nodes, a guard against element sizes far too small for the body.
const MAX_POINTS: usize = 3_000_000;

/// Tetrahedral mesh of one closed body.
pub fn mesh_body(surface: &SurfaceMesh, settings: &MeshSettings) -> Result<TetMesh, FeaError> {
    mesh_body_cancellable(surface, settings, &AtomicBool::new(false))
}

/// [`mesh_body`] that stops with [`FeaError::Cancelled`] soon after `cancel` is set (checked
/// between the meshing stages and in every refinement round). With the flag never set the
/// result is identical to [`mesh_body`].
pub fn mesh_body_cancellable(surface: &SurfaceMesh, settings: &MeshSettings, cancel: &AtomicBool) -> Result<TetMesh, FeaError> {
    let stop = || if cancel.load(Ordering::Relaxed) { Err(FeaError::Cancelled) } else { Ok(()) };
    stop()?;
    let clean = surface.cleaned()?;
    let h = match settings.element_size_mm {
        Some(s) if s.is_finite() && s > 0.0 => s,
        Some(_) => return Err(FeaError::InvalidInput("element size must be positive".into())),
        None => auto_element_size(&clean),
    };
    let mut targets: HashMap<u64, f64> = HashMap::new();
    for r in &settings.refinements {
        if !(r.element_size_mm.is_finite() && r.element_size_mm > 0.0) {
            return Err(FeaError::InvalidInput("refinement size must be positive".into()));
        }
        for f in &r.face_ids {
            let e = targets.entry(*f).or_insert(h);
            *e = e.min(r.element_size_mm);
        }
    }
    let vol = clean.volume();
    let h_min = targets.values().copied().fold(h, f64::min);
    let est = clean.face_ids.iter().len() as f64 + vol / (h * h * h) * 2.0 + {
        let (lo, hi) = clean.bounds();
        let d = dist(lo, hi);
        6.0 * d * d / (h_min * h_min)
    };
    if est > MAX_POINTS as f64 {
        return Err(FeaError::InvalidInput(format!("element size {h} mm is too small for this body (about {est:.0} nodes)")));
    }

    let remeshed = remesh(&clean, h, &targets)?;
    stop()?;
    let mut surf = Surf::new(&remeshed, h, targets);
    surf.enforce_gabriel();
    stop()?;

    // Delaunay refinement: circumcentres of poor tetrahedra are inserted; one that would
    // encroach a surface triangle's protecting sphere splits that triangle instead.
    let mut extra: Vec<V3> = Vec::new();
    let mut recover_attempts = 0;
    for round in 0..MAX_ROUNDS {
        stop()?;
        let lattice = surf.interior_points();
        let spheres = surf.sphere_index(1.0 + 1e-6, 0.0);
        extra.retain(|p| spheres.hit(*p).is_none());
        let mut pts = surf.pos.clone();
        pts.extend_from_slice(&lattice);
        pts.extend_from_slice(&extra);
        let dt = tetrahedralize(&pts)?;
        stop()?;
        let mut tri_key: HashMap<[u32; 3], u32> = HashMap::with_capacity(surf.tris.len());
        for (i, t) in surf.tris.iter().enumerate() {
            tri_key.insert(sorted3(*t), i as u32);
        }
        let mut found = vec![0u8; surf.tris.len()];
        let mut is_surface_face = HashSet::new();
        for (t, v) in dt.tets.iter().enumerate() {
            if !dt.alive[t] {
                continue;
            }
            for (i, f) in FACES.iter().enumerate() {
                let key = sorted3([v[f[0]], v[f[1]], v[f[2]]]);
                if let Some(&s) = tri_key.get(&key) {
                    found[s as usize] += 1;
                    is_surface_face.insert((t as u32, i as u8));
                }
            }
        }
        let missing: Vec<u32> = (0..surf.tris.len() as u32).filter(|&i| found[i as usize] != 2).collect();
        if !missing.is_empty() {
            recover_attempts += 1;
            if recover_attempts > 5 {
                return Err(FeaError::Mesher(format!(
                    "{} surface triangles could not be recovered in the volume mesh (sharp edges or very thin regions?)",
                    missing.len()
                )));
            }
            surf.split_triangles(&missing);
            continue;
        }
        // Outside = reachable from the bounding vertices without crossing the surface.
        let mut outside = vec![false; dt.tets.len()];
        let mut queue = VecDeque::new();
        for (t, v) in dt.tets.iter().enumerate() {
            if dt.alive[t] && v.iter().any(|&x| dt.is_super(x)) {
                outside[t] = true;
                queue.push_back(t as u32);
            }
        }
        while let Some(t) = queue.pop_front() {
            for i in 0..4 {
                let n = dt.nbr[t as usize][i];
                if n == NONE || outside[n as usize] || is_surface_face.contains(&(t, i as u8)) {
                    continue;
                }
                outside[n as usize] = true;
                queue.push_back(n);
            }
        }
        let inside: Vec<u32> = (0..dt.tets.len() as u32).filter(|&t| dt.alive[t as usize] && !outside[t as usize]).collect();
        if inside.iter().any(|&t| dt.tets[t as usize].iter().any(|&x| dt.is_super(x))) {
            return Err(FeaError::Mesher("the surface does not enclose the volume mesh".into()));
        }
        let mut split: Vec<u32> = Vec::new();
        let mut added = 0usize;
        let locator = surf.locator();
        let mut round_pts: HashMap<[i64; 3], Vec<(V3, f64)>> = HashMap::new();
        for &t in &inside {
            let v = dt.tets[t as usize];
            let p = v.map(|i| dt.pts[i as usize]);
            let Some((c, r)) = tet_circumsphere(p) else { continue };
            let lmin = TET_EDGES.iter().map(|[i, j]| dist(p[*i], p[*j])).fold(f64::INFINITY, f64::min);
            if r <= RADIUS_EDGE * lmin {
                continue;
            }
            if let Some(tri) = spheres.hit(c) {
                split.push(tri);
                continue;
            }
            if !locator.inside(c) {
                continue;
            }
            // Batch insertion: keep new points apart from each other.
            let k = cell3(c, h);
            let clash = (-1..=1).any(|dx| {
                (-1..=1).any(|dy| {
                    (-1..=1).any(|dz| {
                        round_pts.get(&[k[0] + dx, k[1] + dy, k[2] + dz]).is_some_and(|l: &Vec<(V3, f64)>| l.iter().any(|(q, rq)| dist(*q, c) < 0.75 * r.max(*rq)))
                    })
                })
            });
            if clash {
                continue;
            }
            round_pts.entry(k).or_default().push((c, r));
            extra.push(c);
            added += 1;
        }
        if (added == 0 && split.is_empty()) || round + 1 == MAX_ROUNDS {
            stop()?;
            let mut pts = dt.pts.clone();
            let tets: Vec<[u32; 4]> = inside.iter().map(|&t| dt.tets[t as usize]).collect();
            surf.optimize(&mut pts, &tets);
            let mut mesh = build_mesh(&pts, &tets, &surf, &tri_key, settings.quadratic, h);
            curve_boundary(&mut mesh, &surface.face_surfaces);
            return Ok(mesh);
        }
        if !split.is_empty() {
            split.sort_unstable();
            split.dedup();
            surf.split_triangles(&split);
        }
    }
    Err(FeaError::Mesher("meshing did not converge".into()))
}

/// Vertex optimisation: passes, and the ball quality above which a vertex is left alone.
const OPT_PASSES: usize = 8;
const OPT_TARGET: f64 = 0.3;
/// A vertex move never shortens an incident edge below this times the mean incident edge
/// (unless it already was), nor makes an incident surface triangle's aspect ratio worse than
/// this (or than it already was).
const OPT_EDGE_FLOOR: f64 = 0.6;
const OPT_ASPECT_CAP: f64 = 2.0;

/// Triangle aspect ratio: longest edge squared * sqrt(3) / (4 area); 1 = equilateral.
fn tri_aspect(p: [V3; 3]) -> f64 {
    let l = (0..3).map(|k| dist2(p[k], p[(k + 1) % 3])).fold(0.0, f64::max);
    let area = 0.5 * norm(tri_normal(p[0], p[1], p[2]));
    if area <= 0.0 { f64::INFINITY } else { l * 3f64.sqrt() / (4.0 * area) }
}

/// Tetrahedra with a circumradius above this times their shortest edge get their
/// circumcentre inserted (the classic Delaunay-refinement bound, which terminates).
const RADIUS_EDGE: f64 = 2.0;
const MAX_ROUNDS: usize = 10;

fn tet_circumsphere(p: [V3; 4]) -> Option<(V3, f64)> {
    let b = sub(p[1], p[0]);
    let c = sub(p[2], p[0]);
    let d = sub(p[3], p[0]);
    let den = 2.0 * dot(b, cross(c, d));
    if den == 0.0 {
        return None;
    }
    let num = add(add(scale(cross(c, d), dot(b, b)), scale(cross(d, b), dot(c, c))), scale(cross(b, c), dot(d, d)));
    let off = scale(num, 1.0 / den);
    Some((add(p[0], off), norm(off)))
}

fn sorted3(mut t: [u32; 3]) -> [u32; 3] {
    t.sort_unstable();
    t
}

fn ek(a: u32, b: u32) -> (u32, u32) {
    (a.min(b), a.max(b))
}

#[allow(clippy::too_many_arguments)]
fn build_mesh(pts: &[V3], tets: &[[u32; 4]], surf: &Surf, tri_key: &HashMap<[u32; 3], u32>, quadratic: bool, h: f64) -> TetMesh {
    let mut remap = vec![u32::MAX; pts.len()];
    let mut nodes = Vec::new();
    let mut out_tets = Vec::with_capacity(tets.len());
    for t in tets {
        let v = t.map(|x| {
            if remap[x as usize] == u32::MAX {
                remap[x as usize] = nodes.len() as u32;
                nodes.push(pts[x as usize]);
            }
            remap[x as usize]
        });
        out_tets.push(v);
    }
    let corner_node_count = nodes.len();
    let mut mid_nodes = Vec::new();
    let mut edge_node: HashMap<(u32, u32), u32> = HashMap::new();
    if quadratic {
        for v in &out_tets {
            let m = TET_EDGES.map(|[i, j]| {
                let (a, b) = (v[i], v[j]);
                *edge_node.entry(ek(a, b)).or_insert_with(|| {
                    nodes.push(mid(nodes[a as usize], nodes[b as usize]));
                    (nodes.len() - 1) as u32
                })
            });
            mid_nodes.push(m);
        }
    }
    let mut boundary = Vec::new();
    for (e, &v) in tets.iter().enumerate() {
        for (i, f) in FACES.iter().enumerate() {
            let corners_old = [v[f[0]], v[f[1]], v[f[2]]];
            if let Some(&s) = tri_key.get(&sorted3(corners_old)) {
                let corners = corners_old.map(|x| remap[x as usize]);
                let mids = quadratic.then(|| [ek(corners[0], corners[1]), ek(corners[1], corners[2]), ek(corners[2], corners[0])].map(|k| edge_node[&k]));
                boundary.push(BoundaryFace { element: e as u32, local_face: i as u8, corners, mids, face_id: surf.face[s as usize] });
            }
        }
    }
    TetMesh {
        nodes,
        corner_node_count,
        order: if quadratic { ElementOrder::Quadratic } else { ElementOrder::Linear },
        tets: out_tets,
        mid_nodes,
        boundary,
        element_size_mm: h,
    }
}

/// The closest point to `p` on every surface in `s` (alternating projections; one surface is
/// a plain projection, two or more converge to their intersection curve).
fn project_onto(p: V3, s: &[FaceSurface]) -> V3 {
    let mut q = p;
    for _ in 0..if s.len() > 1 { 50 } else { 1 } {
        let before = q;
        for f in s {
            q = f.project(q);
        }
        if dist2(q, before) < 1e-28 {
            break;
        }
    }
    q
}

/// Puts the boundary nodes of faces with an exact surface on it: corners are projected, every
/// mid-edge node is re-placed at the midpoint of its (moved) corners and, on such a face,
/// projected too. A node farther than `h / 4` from its surface is left alone (a surface that
/// does not match the facets). An element that would invert or nearly so keeps its original
/// straight nodes (its neighbours re-checked), so every element stays valid.
fn curve_boundary(mesh: &mut TetMesh, surfaces: &BTreeMap<u64, FaceSurface>) {
    if surfaces.is_empty() {
        return;
    }
    let quadratic = mesh.order == ElementOrder::Quadratic;
    let mut node_faces: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
    for b in &mesh.boundary {
        if surfaces.contains_key(&b.face_id) {
            for n in b.nodes() {
                let l = node_faces.entry(n).or_default();
                if !l.contains(&b.face_id) {
                    l.push(b.face_id);
                }
            }
        }
    }
    if node_faces.is_empty() {
        return;
    }
    let orig = mesh.nodes.clone();
    let corners = mesh.corner_node_count as u32;
    // Mid-edge node -> its corners, in node order.
    let mut mid_edge: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
    for (t, m) in mesh.tets.iter().zip(&mesh.mid_nodes) {
        for (k, [i, j]) in TET_EDGES.iter().enumerate() {
            mid_edge.insert(m[k], (t[*i], t[*j]));
        }
    }
    let limit = 0.25 * mesh.element_size_mm;
    let target = |n: u32, p: V3| -> Option<V3> {
        let s: Vec<FaceSurface> = node_faces.get(&n)?.iter().map(|f| surfaces[f]).collect();
        let q = project_onto(p, &s);
        (dist(p, q) <= limit).then_some(q)
    };
    let corner_target: BTreeMap<u32, V3> = node_faces.keys().filter(|&&n| n < corners).filter_map(|&n| Some((n, target(n, orig[n as usize])?))).collect();
    // Elements touching a curved node.
    let mut affected: Vec<usize> = Vec::new();
    for e in 0..mesh.tets.len() {
        if mesh.element_nodes(e).iter().any(|n| node_faces.contains_key(n)) {
            affected.push(e);
        }
    }
    let mut frozen = vec![false; mesh.nodes.len()];
    for _round in 0..20 {
        for (&n, &q) in &corner_target {
            mesh.nodes[n as usize] = if frozen[n as usize] { orig[n as usize] } else { q };
        }
        for (&m, &(a, b)) in &mid_edge {
            let base = mid(mesh.nodes[a as usize], mesh.nodes[b as usize]);
            mesh.nodes[m as usize] = match frozen[m as usize] {
                true => orig[m as usize],
                false => target(m, base).unwrap_or(base),
            };
        }
        let mut bad = Vec::new();
        for &e in &affected {
            let x = mesh.element_positions(e);
            let straight: Vec<V3> = mesh.element_nodes(e).iter().map(|&n| orig[n as usize]).collect();
            if crate::element::min_jacobian(&x, quadratic) <= 0.05 * crate::element::min_jacobian(&straight, quadratic) {
                bad.push(e);
            }
        }
        if bad.is_empty() {
            return;
        }
        for e in bad {
            for n in mesh.element_nodes(e) {
                frozen[n as usize] = true;
            }
        }
    }
    mesh.nodes = orig;
}

#[derive(Clone, Copy, Debug)]
enum Freedom {
    Fixed,
    Plane(V3),
    Line(V3),
}

/// The surface being refined: an edge-indexed triangle mesh.
struct Surf {
    pos: Vec<V3>,
    tris: Vec<[u32; 3]>,
    face: Vec<u64>,
    edges: HashMap<(u32, u32), [u32; 2]>,
    n_input: usize,
    h: f64,
    targets: HashMap<u64, f64>,
    rng: Rng,
}

impl Surf {
    fn new(s: &SurfaceMesh, h: f64, targets: HashMap<u64, f64>) -> Self {
        let mut me = Self {
            pos: s.positions.clone(),
            tris: s.triangles.clone(),
            face: s.face_ids.clone(),
            edges: HashMap::new(),
            n_input: 0,
            h,
            targets,
            rng: Rng::new(0x5EED_F00D),
        };
        for t in 0..me.tris.len() {
            let tri = me.tris[t];
            for k in 0..3 {
                me.edge_add(tri[k], tri[(k + 1) % 3], t as u32);
            }
        }
        me
    }

    fn edge_add(&mut self, a: u32, b: u32, t: u32) {
        let e = self.edges.entry(ek(a, b)).or_insert([NONE; 2]);
        if e[0] == NONE {
            e[0] = t;
        } else {
            e[1] = t;
        }
    }

    fn edge_replace(&mut self, a: u32, b: u32, old: u32, new: u32) {
        if let Some(e) = self.edges.get_mut(&ek(a, b)) {
            if e[0] == old {
                e[0] = new;
            } else if e[1] == old {
                e[1] = new;
            }
        }
    }

    fn target(&self, t: u32) -> f64 {
        self.targets.get(&self.face[t as usize]).copied().unwrap_or(self.h)
    }

    fn longest_edge(&self, t: u32) -> (u32, u32) {
        let tri = self.tris[t as usize];
        (0..3)
            .map(|k| (tri[k], tri[(k + 1) % 3]))
            .max_by(|x, y| dist2(self.pos[x.0 as usize], self.pos[x.1 as usize]).total_cmp(&dist2(self.pos[y.0 as usize], self.pos[y.1 as usize])))
            .unwrap()
    }

    fn split(&mut self, a: u32, b: u32) -> u32 {
        let ts = self.edges.remove(&ek(a, b)).expect("split of a missing edge");
        let m = self.pos.len() as u32;
        self.pos.push(mid(self.pos[a as usize], self.pos[b as usize]));
        for &t in &ts {
            let tri = self.tris[t as usize];
            let k = (0..3)
                .find(|&k| {
                    let (x, y) = (tri[k], tri[(k + 1) % 3]);
                    (x == a && y == b) || (x == b && y == a)
                })
                .expect("edge not in its triangle");
            let (x, y, c) = (tri[k], tri[(k + 1) % 3], tri[(k + 2) % 3]);
            self.tris[t as usize] = [x, m, c];
            let nt = self.tris.len() as u32;
            self.tris.push([m, y, c]);
            self.face.push(self.face[t as usize]);
            self.edge_replace(y, c, t, nt);
            self.edge_add(x, m, t);
            self.edge_add(m, y, nt);
            self.edge_add(m, c, t);
            self.edge_add(m, c, nt);
        }
        m
    }

    fn unit_normal(&self, t: u32) -> V3 {
        let [a, b, c] = self.tris[t as usize].map(|i| self.pos[i as usize]);
        normalized(tri_normal(a, b, c))
    }

    /// Whether the edge is a crease: different faces or not coplanar.
    fn is_crease(&self, e: [u32; 2]) -> bool {
        self.face[e[0] as usize] != self.face[e[1] as usize] || dot(self.unit_normal(e[0]), self.unit_normal(e[1])) < 1.0 - 1e-10
    }

    /// Flips edge `a-b` inside a planar face when that makes it locally Delaunay.
    fn try_flip(&mut self, a: u32, b: u32) -> bool {
        let Some(&[t1, t2]) = self.edges.get(&ek(a, b)) else { return false };
        if t1 == NONE || t2 == NONE || self.face[t1 as usize] != self.face[t2 as usize] {
            return false;
        }
        let has = |t: u32, x: u32, y: u32| {
            let tri = self.tris[t as usize];
            (0..3).any(|k| tri[k] == x && tri[(k + 1) % 3] == y)
        };
        let (t1, t2) = if has(t1, a, b) { (t1, t2) } else { (t2, t1) };
        if !has(t1, a, b) || !has(t2, b, a) {
            return false;
        }
        let third = |t: u32| *self.tris[t as usize].iter().find(|&&x| x != a && x != b).unwrap();
        let c = third(t1);
        let d = third(t2);
        if c == d || self.edges.contains_key(&ek(c, d)) {
            return false;
        }
        let [pa, pb, pc, pd] = [a, b, c, d].map(|i| self.pos[i as usize]);
        let n1 = tri_normal(pa, pb, pc);
        let n2 = tri_normal(pb, pa, pd);
        let (l1, l2) = (norm(n1), norm(n2));
        if l1 <= 0.0 || l2 <= 0.0 || dot(n1, n2) < (1.0 - 1e-10) * l1 * l2 {
            return false;
        }
        let angle = |p: V3, q: V3, r: V3| {
            let u = sub(q, p);
            let v = sub(r, p);
            norm(cross(u, v)).atan2(dot(u, v))
        };
        if angle(pc, pa, pb) + angle(pd, pa, pb) <= PI + 1e-9 {
            return false;
        }
        let n = scale(n1, 1.0 / l1);
        let m1 = tri_normal(pa, pd, pc);
        let m2 = tri_normal(pd, pb, pc);
        let min_area = 1e-6 * (l1 + l2);
        if dot(m1, n) <= min_area || dot(m2, n) <= min_area {
            return false;
        }
        self.edges.remove(&ek(a, b));
        self.tris[t1 as usize] = [a, d, c];
        self.tris[t2 as usize] = [d, b, c];
        self.edges.insert(ek(c, d), [t1, t2]);
        self.edge_replace(a, d, t2, t1);
        self.edge_replace(b, c, t1, t2);
        true
    }

    fn flip_all(&mut self) {
        for _ in 0..100 {
            let mut keys: Vec<(u32, u32)> = self.edges.keys().copied().collect();
            keys.sort_unstable();
            let mut any = false;
            for (a, b) in keys {
                if self.try_flip(a, b) {
                    any = true;
                }
            }
            if !any {
                return;
            }
        }
    }

    fn vertex_tris(&self) -> Vec<Vec<u32>> {
        let mut vt = vec![Vec::new(); self.pos.len()];
        for (t, tri) in self.tris.iter().enumerate() {
            for &v in tri {
                vt[v as usize].push(t as u32);
            }
        }
        vt
    }

    fn freedoms(&self, vt: &[Vec<u32>]) -> (Vec<Freedom>, Vec<Vec<u32>>) {
        let mut creases: Vec<Vec<u32>> = vec![Vec::new(); self.pos.len()];
        let mut nbrs: Vec<Vec<u32>> = vec![Vec::new(); self.pos.len()];
        // Sorted: the crease order picks a `Line` direction, whose sign steers the jitter.
        let mut edges: Vec<((u32, u32), [u32; 2])> = self.edges.iter().map(|(k, v)| (*k, *v)).collect();
        edges.sort_unstable_by_key(|e| e.0);
        for ((a, b), t) in edges {
            nbrs[a as usize].push(b);
            nbrs[b as usize].push(a);
            if self.is_crease(t) {
                creases[a as usize].push(b);
                creases[b as usize].push(a);
            }
        }
        let fr = (0..self.pos.len())
            .map(|v| {
                if v < self.n_input || vt[v].is_empty() {
                    return Freedom::Fixed;
                }
                match creases[v].len() {
                    0 => Freedom::Plane(self.unit_normal(vt[v][0])),
                    2 => {
                        let p = self.pos[v];
                        let d0 = sub(self.pos[creases[v][0] as usize], p);
                        let d1 = sub(self.pos[creases[v][1] as usize], p);
                        let c = norm(cross(d0, d1));
                        if c <= 1e-9 * norm(d0) * norm(d1) && dot(d0, d1) < 0.0 { Freedom::Line(normalized(d0)) } else { Freedom::Fixed }
                    }
                    _ => Freedom::Fixed,
                }
            })
            .collect();
        (fr, nbrs)
    }

    /// Moves `v` to `p` if every incident triangle keeps a healthy orientation.
    fn try_move(&mut self, v: usize, p: V3, vt: &[Vec<u32>]) -> bool {
        let old = self.pos[v];
        let mut ok = true;
        let normals: Vec<V3> = vt[v].iter().map(|&t| {
            let [a, b, c] = self.tris[t as usize].map(|i| self.pos[i as usize]);
            tri_normal(a, b, c)
        }).collect();
        self.pos[v] = p;
        for (k, &t) in vt[v].iter().enumerate() {
            let [a, b, c] = self.tris[t as usize].map(|i| self.pos[i as usize]);
            let n = tri_normal(a, b, c);
            let n0 = normals[k];
            if dot(n, n0) <= 0.2 * dot(n0, n0) {
                ok = false;
                break;
            }
        }
        if !ok {
            self.pos[v] = old;
        }
        ok
    }

    /// Tangential smoothing and a deterministic jitter of the movable vertices `>= first`.
    fn relax(&mut self, first: usize, smooth: bool) {
        let vt = self.vertex_tris();
        let (fr, nbrs) = self.freedoms(&vt);
        for _ in 0..(if smooth { 3 } else { 0 }) {
            for v in first..self.pos.len() {
                let p = self.pos[v];
                let target = match fr[v] {
                    Freedom::Fixed => continue,
                    Freedom::Plane(n) => {
                        if nbrs[v].is_empty() {
                            continue;
                        }
                        let mut c = [0.0; 3];
                        for &u in &nbrs[v] {
                            c = add(c, self.pos[u as usize]);
                        }
                        let c = scale(c, 1.0 / nbrs[v].len() as f64);
                        let d = sub(c, p);
                        add(p, sub(d, scale(n, dot(d, n))))
                    }
                    Freedom::Line(_) => continue,
                };
                let np = mid(p, target);
                self.try_move(v, np, &vt);
            }
        }
        for v in first..self.pos.len() {
            let p = self.pos[v];
            let lmin = nbrs[v].iter().map(|&u| dist(self.pos[u as usize], p)).fold(f64::INFINITY, f64::min);
            if !lmin.is_finite() {
                continue;
            }
            let amp = 0.12 * lmin;
            let dir = match fr[v] {
                Freedom::Fixed => continue,
                Freedom::Plane(n) => {
                    let r = [self.rng.sym(), self.rng.sym(), self.rng.sym()];
                    sub(r, scale(n, dot(r, n)))
                }
                Freedom::Line(d) => scale(d, self.rng.sym()),
            };
            self.try_move(v, add(p, scale(dir, amp)), &vt);
        }
    }

    /// Bisects the longest edge of each listed triangle, then relaxes, flips and restores the
    /// Gabriel property.
    fn split_triangles(&mut self, tris: &[u32]) {
        let before = self.pos.len();
        let edges: Vec<(u32, u32)> = tris.iter().map(|&t| self.longest_edge(t)).collect();
        for (a, b) in edges {
            if self.edges.contains_key(&ek(a, b)) {
                self.split(a, b);
            }
        }
        self.relax(before, false);
        self.flip_all();
        self.enforce_gabriel();
    }

    /// Improves the worst tetrahedra by moving vertices with fixed connectivity: interior
    /// vertices freely, surface vertices within their plane or along their straight crease
    /// (so the surface geometry and face tags are unchanged). A move is kept only when it
    /// raises the worst shape quality of the vertex's ball.
    fn optimize(&mut self, pts: &mut [V3], tets: &[[u32; 4]]) {
        let vt = self.vertex_tris();
        let (fr, _) = self.freedoms(&vt);
        let ns = self.pos.len();
        let mut ball: Vec<Vec<u32>> = vec![Vec::new(); pts.len()];
        for (t, v) in tets.iter().enumerate() {
            for &x in v {
                ball[x as usize].push(t as u32);
            }
        }
        let ball_min = |pts: &[V3], v: usize| ball[v].iter().map(|&t| tet_quality(tets[t as usize].map(|i| pts[i as usize]))).fold(1.0, f64::min);
        let project = |v: usize, d: V3| -> Option<V3> {
            if v >= ns {
                return Some(d);
            }
            match fr[v] {
                Freedom::Fixed => None,
                Freedom::Plane(n) => Some(sub(d, scale(n, dot(d, n)))),
                Freedom::Line(l) => Some(scale(l, dot(d, l))),
            }
        };
        for _pass in 0..OPT_PASSES {
            let mut improved = 0;
            for v in 0..pts.len() {
                if ball[v].is_empty() {
                    continue;
                }
                let q0 = ball_min(pts, v);
                if q0 >= OPT_TARGET {
                    continue;
                }
                let p0 = pts[v];
                let mut nb: Vec<u32> = ball[v].iter().flat_map(|&t| tets[t as usize]).filter(|&x| x as usize != v).collect();
                nb.sort_unstable();
                nb.dedup();
                let lavg = nb.iter().map(|&x| dist(pts[x as usize], p0)).sum::<f64>() / nb.len() as f64;
                let mut cands: Vec<V3> = Vec::new();
                let mut cen = [0.0; 3];
                for &x in &nb {
                    cen = add(cen, pts[x as usize]);
                }
                cen = scale(cen, 1.0 / nb.len() as f64);
                cands.push(sub(cen, p0));
                cands.push(scale(sub(cen, p0), 0.5));
                // Away from the face opposite `v` in its worst tetrahedron.
                if let Some(&tw) = ball[v].iter().min_by(|a, b| {
                    tet_quality(tets[**a as usize].map(|i| pts[i as usize])).total_cmp(&tet_quality(tets[**b as usize].map(|i| pts[i as usize])))
                }) {
                    let t = tets[tw as usize];
                    let k = t.iter().position(|&x| x as usize == v).unwrap();
                    let f = FACES[k];
                    let n = normalized(tri_normal(pts[t[f[0]] as usize], pts[t[f[1]] as usize], pts[t[f[2]] as usize]));
                    // FACES are outward, so the inside of the tet is along -n.
                    for s in [0.05, 0.1, 0.2, 0.3] {
                        cands.push(scale(n, -s * lavg));
                    }
                }
                for _ in 0..8 {
                    let r = [self.rng.sym(), self.rng.sym(), self.rng.sym()];
                    cands.push(scale(r, 0.15 * lavg));
                }
                // Guards: no incident edge much shorter than before, and (surface vertices) no
                // incident surface triangle worse shaped than before, so a better worst
                // tetrahedron is never bought with a short edge or a skinny surface triangle.
                let min_edge = |pts: &[V3]| nb.iter().map(|&x| dist(pts[x as usize], pts[v])).fold(f64::INFINITY, f64::min);
                let surf_aspect = |pts: &[V3]| if v < ns { vt[v].iter().map(|&t| tri_aspect(self.tris[t as usize].map(|i| pts[i as usize]))).fold(0.0, f64::max) } else { 0.0 };
                let edge_floor = min_edge(pts).min(OPT_EDGE_FLOOR * lavg);
                let aspect_cap = surf_aspect(pts).max(OPT_ASPECT_CAP);
                let mut best = (q0, p0);
                for d in cands {
                    let Some(d) = project(v, d) else { break };
                    pts[v] = add(p0, d);
                    let q = ball_min(pts, v);
                    if q > best.0 && min_edge(pts) >= edge_floor && surf_aspect(pts) <= aspect_cap {
                        best = (q, pts[v]);
                    }
                }
                pts[v] = best.1;
                if best.0 > q0 {
                    improved += 1;
                    if v < ns {
                        self.pos[v] = best.1;
                    }
                }
            }
            if improved == 0 {
                break;
            }
        }
    }

    /// Splits triangles whose smallest circumsphere contains another surface vertex.
    fn enforce_gabriel(&mut self) {
        for _pass in 0..40 {
            let bad = self.gabriel_violations();
            if bad.is_empty() {
                return;
            }
            let before = self.pos.len();
            let mut any = false;
            for t in bad {
                let (a, b) = self.longest_edge(t);
                let l = dist(self.pos[a as usize], self.pos[b as usize]);
                if l < 0.02 * self.target(t) {
                    continue;
                }
                if self.edges.contains_key(&ek(a, b)) {
                    self.split(a, b);
                    any = true;
                }
            }
            if !any {
                return;
            }
            self.relax(before, false);
            self.flip_all();
        }
    }

    fn gabriel_violations(&self) -> Vec<u32> {
        let cell = self.h;
        let key = |p: V3| [(p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64, (p[2] / cell).floor() as i64];
        let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        for (i, p) in self.pos.iter().enumerate() {
            grid.entry(key(*p)).or_default().push(i as u32);
        }
        let mut bad = Vec::new();
        for (t, tri) in self.tris.iter().enumerate() {
            let [a, b, c] = tri.map(|i| self.pos[i as usize]);
            let (center, r) = tri_circumsphere(a, b, c);
            if r > 4.0 * self.h {
                bad.push(t as u32);
                continue;
            }
            let reff = r * (1.0 + 1e-6);
            let lo = key(sub(center, [reff; 3]));
            let hi = key(add(center, [reff; 3]));
            let mut hit = false;
            'cells: for x in lo[0]..=hi[0] {
                for y in lo[1]..=hi[1] {
                    for z in lo[2]..=hi[2] {
                        if let Some(list) = grid.get(&[x, y, z]) {
                            for &v in list {
                                if !tri.contains(&v) && dist2(self.pos[v as usize], center) < reff * reff {
                                    hit = true;
                                    break 'cells;
                                }
                            }
                        }
                    }
                }
            }
            if hit {
                bad.push(t as u32);
            }
        }
        bad
    }

    /// Protecting spheres of the surface triangles: radius `max(factor * R, min_radius)` around
    /// each triangle's circumcentre.
    fn sphere_index(&self, factor: f64, min_radius: f64) -> SphereIndex {
        let cell = self.h;
        let mut spheres = Vec::with_capacity(self.tris.len());
        let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        for (t, tri) in self.tris.iter().enumerate() {
            let [p, q, r] = tri.map(|i| self.pos[i as usize]);
            let (c, rad) = tri_circumsphere(p, q, r);
            let rho = (factor * rad).max(min_radius);
            spheres.push((c, rho));
            let b0 = cell3(sub(c, [rho; 3]), cell);
            let b1 = cell3(add(c, [rho; 3]), cell);
            for x in b0[0]..=b1[0] {
                for y in b0[1]..=b1[1] {
                    for z in b0[2]..=b1[2] {
                        grid.entry([x, y, z]).or_default().push(t as u32);
                    }
                }
            }
        }
        SphereIndex { cell, spheres, grid }
    }

    fn locator(&self) -> Locator<'_> {
        let cell = self.h;
        let mut buckets: HashMap<[i64; 2], Vec<u32>> = HashMap::new();
        for (t, tri) in self.tris.iter().enumerate() {
            let [p, q, r] = tri.map(|i| self.pos[i as usize]);
            if tri_normal(p, q, r)[2] == 0.0 {
                continue;
            }
            let b0 = cell2(p[0].min(q[0]).min(r[0]), p[1].min(q[1]).min(r[1]), cell);
            let b1 = cell2(p[0].max(q[0]).max(r[0]), p[1].max(q[1]).max(r[1]), cell);
            for x in b0[0]..=b1[0] {
                for y in b0[1]..=b1[1] {
                    buckets.entry([x, y]).or_default().push(t as u32);
                }
            }
        }
        Locator { surf: self, cell, buckets }
    }

    /// Body-centred cubic lattice points strictly inside the surface and outside every
    /// triangle's (enlarged) protecting sphere.
    fn interior_points(&self) -> Vec<V3> {
        let a = self.h * LATTICE_SCALE;
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in &self.pos {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let locator = self.locator();
        let spheres = self.sphere_index(1.2, 0.45 * a);
        let off = [0.313_7 * a, 0.271_3 * a, 0.141_7 * a];
        let n = [((hi[0] - lo[0]) / a).ceil() as i64 + 1, ((hi[1] - lo[1]) / a).ceil() as i64 + 1, ((hi[2] - lo[2]) / a).ceil() as i64 + 1];
        let mut out = Vec::new();
        let mut zs: Vec<f64> = Vec::new();
        for sub_l in [0.0, 0.5] {
            for i in -1..n[0] {
                let x = lo[0] + off[0] + (i as f64 + sub_l) * a;
                for j in -1..n[1] {
                    let y = lo[1] + off[1] + (j as f64 + sub_l) * a;
                    locator.column(x, y, &mut zs);
                    if zs.is_empty() {
                        continue;
                    }
                    for k in -1..n[2] {
                        let z = lo[2] + off[2] + (k as f64 + sub_l) * a;
                        if zs.partition_point(|&w| w < z) % 2 == 0 {
                            continue;
                        }
                        let p = [x, y, z];
                        if spheres.hit(p).is_none() {
                            out.push(p);
                        }
                    }
                }
            }
        }
        out
    }
}

/// Lattice spacing relative to the element size (BCC edges are `0.87 a` and `a`).
const LATTICE_SCALE: f64 = 1.1;

fn cell3(p: V3, cell: f64) -> [i64; 3] {
    [(p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64, (p[2] / cell).floor() as i64]
}

fn cell2(x: f64, y: f64, cell: f64) -> [i64; 2] {
    [(x / cell).floor() as i64, (y / cell).floor() as i64]
}

struct SphereIndex {
    cell: f64,
    spheres: Vec<(V3, f64)>,
    grid: HashMap<[i64; 3], Vec<u32>>,
}

impl SphereIndex {
    /// A surface triangle whose sphere strictly contains `p`.
    fn hit(&self, p: V3) -> Option<u32> {
        self.grid.get(&cell3(p, self.cell))?.iter().copied().find(|&t| {
            let (c, rho) = self.spheres[t as usize];
            dist2(p, c) < rho * rho
        })
    }
}

/// Inside / outside tests by vertical ray parity.
struct Locator<'a> {
    surf: &'a Surf,
    cell: f64,
    buckets: HashMap<[i64; 2], Vec<u32>>,
}

impl Locator<'_> {
    /// Sorted heights where the vertical line through `(x, y)` crosses the surface.
    fn column(&self, x: f64, y: f64, zs: &mut Vec<f64>) {
        zs.clear();
        let Some(list) = self.buckets.get(&cell2(x, y, self.cell)) else { return };
        let pt = robust::Coord { x, y };
        let c2 = |v: V3| robust::Coord { x: v[0], y: v[1] };
        for &t in list {
            let [p, q, r] = self.surf.tris[t as usize].map(|i| self.surf.pos[i as usize]);
            let o1 = robust::orient2d(c2(p), c2(q), pt);
            let o2 = robust::orient2d(c2(q), c2(r), pt);
            let o3 = robust::orient2d(c2(r), c2(p), pt);
            let inside = (o1 > 0.0 && o2 > 0.0 && o3 > 0.0) || (o1 < 0.0 && o2 < 0.0 && o3 < 0.0);
            if !inside {
                continue;
            }
            let nrm = tri_normal(p, q, r);
            zs.push(p[2] - (nrm[0] * (x - p[0]) + nrm[1] * (y - p[1])) / nrm[2]);
        }
        zs.sort_by(f64::total_cmp);
    }

    fn inside(&self, p: V3) -> bool {
        let mut zs = Vec::new();
        self.column(p[0], p[1], &mut zs);
        zs.partition_point(|&w| w < p[2]) % 2 == 1
    }
}
