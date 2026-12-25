//! Linear static analysis: fixtures, loads, contacts, sparse solve and results.
//!
//! Small-strain isotropic linear elasticity on the bodies' tetrahedral meshes. Axis-aligned
//! constraints (fixed, prescribed components) are eliminated from the system; oblique ones
//! (roller, pinned, contact ties) are penalty rows `alpha c c^T` with `alpha` about `1e6` times
//! the mean stiffness diagonal. The reduced system is symmetric positive definite and solved by
//! a sparse Cholesky factorization (`faer`, AMD ordering) with two steps of iterative
//! refinement. Before solving, the constraint rows are checked against the rigid-body modes of
//! every body, so a model that can still move freely is reported by name instead of producing a
//! singular matrix or NaNs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};

use faer::Side;
use rayon::prelude::*;
use faer::linalg::solvers::Solve;
use faer::sparse::{SparseColMatRef, SymbolicSparseColMatRef};

use crate::FeaError;
use crate::contact::{Contact, contact_rows};
use crate::element::{Lame, body_force_weights, face_points, node_l, stiffness, stress_at, von_mises};
use crate::geom::{V3, add, cross, dot, norm, normalized, scale, solve3, sub, sym_eigen, tri_normal};
use crate::mesh::{ElementOrder, TetMesh};

/// Linear elastic isotropic material (mm-N-MPa units).
#[derive(Clone, Debug, PartialEq)]
pub struct Material {
    /// Young's modulus, MPa.
    pub youngs_modulus_mpa: f64,
    /// Poisson's ratio, `0 <= nu < 0.5`.
    pub poisson_ratio: f64,
    /// Density, tonne/mm^3 (`g/cm^3 * 1e-9`), used by gravity loads.
    pub density_t_mm3: f64,
    /// Yield strength, MPa (safety factor = yield / von Mises); 0 = not known.
    pub yield_strength_mpa: f64,
}

impl Material {
    /// Structural steel: 210 GPa, 0.3, 7.85 g/cm^3, 235 MPa.
    pub fn steel() -> Self {
        Self { youngs_modulus_mpa: 210_000.0, poisson_ratio: 0.3, density_t_mm3: 7.85e-9, yield_strength_mpa: 235.0 }
    }

    fn problem(&self) -> Option<String> {
        if !(self.youngs_modulus_mpa.is_finite() && self.youngs_modulus_mpa > 0.0) {
            return Some("Young's modulus must be positive".into());
        }
        if !(self.poisson_ratio.is_finite() && (0.0..0.5).contains(&self.poisson_ratio)) {
            return Some("Poisson's ratio must be in [0, 0.5)".into());
        }
        if !(self.density_t_mm3.is_finite() && self.density_t_mm3 >= 0.0) {
            return Some("density must not be negative".into());
        }
        if !(self.yield_strength_mpa.is_finite() && self.yield_strength_mpa >= 0.0) {
            return Some("yield strength must not be negative".into());
        }
        None
    }
}

/// One meshed body with its material.
#[derive(Clone, Debug)]
pub struct Body {
    pub mesh: TetMesh,
    pub material: Material,
}

/// A face of a body: `body` indexes [`StaticModel::bodies`], `face_id` is a boundary face id of
/// its mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FaceRef {
    pub body: usize,
    pub face_id: u64,
}

/// How a fixture holds its faces (mirrors `SimFixtureKind`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FixtureKind {
    /// All displacement components zero.
    Fixed,
    /// Hinge on cylindrical faces: radial and axial displacement zero, rotation about the
    /// fitted cylinder axis free.
    Pinned,
    /// Displacement along the face normal zero, sliding in the face plane free.
    Roller,
    /// Prescribed displacement components (mm); `None` components are free.
    PrescribedDisplacement { displacement_mm: [Option<f64>; 3] },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fixture {
    pub kind: FixtureKind,
    pub faces: Vec<FaceRef>,
}

/// Direction of a face force (mirrors `SimForceDirection`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ForceDirection {
    /// A fixed direction (normalized; must not be zero).
    Vector([f64; 3]),
    /// Along each face's inward normal (pushing into the body; a negative magnitude pulls).
    Normal,
}

/// A load (mirrors `SimLoadKind`).
#[derive(Clone, Debug, PartialEq)]
pub enum Load {
    /// Total force `magnitude_n` (N) spread uniformly over the faces by area.
    Force { faces: Vec<FaceRef>, direction: ForceDirection, magnitude_n: f64 },
    /// Uniform pressure (MPa) on the faces; positive pushes into the body.
    Pressure { faces: Vec<FaceRef>, pressure_mpa: f64 },
    /// Body acceleration (mm/s^2) on every body, by density.
    Gravity { acceleration_mm_s2: [f64; 3] },
}

/// A linear static study.
#[derive(Clone, Debug, Default)]
pub struct StaticModel {
    pub bodies: Vec<Body>,
    pub fixtures: Vec<Fixture>,
    pub loads: Vec<Load>,
    pub contacts: Vec<Contact>,
    /// Contact nodes farther than this (or 2 % of the other side's element size, whichever is
    /// larger) from the other side's faces are left untied, mm.
    pub contact_tolerance_mm: f64,
}

/// Per-body results; node arrays are indexed like `TetMesh::nodes`, element arrays like
/// `TetMesh::tets`.
#[derive(Clone, Debug, PartialEq)]
pub struct BodyResult {
    /// Displacement per node, mm.
    pub displacements_mm: Vec<[f64; 3]>,
    /// Element stresses averaged to the nodes, von Mises, MPa.
    pub node_von_mises_mpa: Vec<f64>,
    /// Stress at each element's centroid `[xx, yy, zz, xy, yz, zx]`, MPa.
    pub element_stress_mpa: Vec<[f64; 6]>,
    /// Von Mises stress at each element's centroid, MPa.
    pub element_von_mises_mpa: Vec<f64>,
    pub max_displacement_mm: f64,
    /// Largest of the element and node von Mises values, MPa.
    pub max_von_mises_mpa: f64,
    /// `yield / max_von_mises` (`None` when unstressed).
    pub safety_factor: Option<f64>,
}

/// Results of [`solve_static`].
#[derive(Clone, Debug, PartialEq)]
pub struct StaticResult {
    pub bodies: Vec<BodyResult>,
    /// Force each fixture exerts on the model, N (sum over its nodes; a node shared by two
    /// fixtures counts for the first).
    pub fixture_reactions_n: Vec<[f64; 3]>,
    /// Total support force, N (equals minus the total applied load).
    pub total_reaction_n: [f64; 3],
    pub max_displacement_mm: f64,
    pub max_von_mises_mpa: f64,
    /// Smallest body safety factor.
    pub min_safety_factor: Option<f64>,
    /// Unknowns of the solved system.
    pub dof_count: usize,
}

/// A linear constraint `sum c_k u_k = rhs` over global DOFs (`3 node + component`).
#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub terms: Vec<(usize, f64)>,
    pub rhs: f64,
    /// A separating-contact row `sum c_k u_k >= rhs`, enforced only while in compression.
    pub unilateral: bool,
}

/// Penalty factor relative to the mean stiffness diagonal.
const PENALTY: f64 = 1e6;
/// Elements per parallel batch (the cancel flag is checked between batches).
const ELEMENT_CHUNK: usize = 1024;

fn element_chunks(n: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    (0..n.div_ceil(ELEMENT_CHUNK)).map(move |c| c * ELEMENT_CHUNK..((c + 1) * ELEMENT_CHUNK).min(n))
}

/// Active-set iterations of separating contacts before giving up.
const MAX_CONTACT_ITERATIONS: usize = 50;

/// Node offsets of each body in the global numbering.
pub(crate) struct Layout {
    pub offsets: Vec<usize>,
    pub nodes: usize,
}

impl Layout {
    fn new(bodies: &[Body]) -> Self {
        let mut offsets = Vec::with_capacity(bodies.len());
        let mut n = 0;
        for b in bodies {
            offsets.push(n);
            n += b.mesh.nodes.len();
        }
        Self { offsets, nodes: n }
    }
}

/// Unit outward normal of a boundary face.
pub(crate) fn face_normal(mesh: &TetMesh, b: &crate::mesh::BoundaryFace) -> V3 {
    let [p, q, r] = b.corners.map(|i| mesh.nodes[i as usize]);
    normalized(tri_normal(p, q, r))
}

fn check_faces(model: &StaticModel, faces: &[FaceRef], what: &str) -> Result<(), FeaError> {
    if faces.is_empty() {
        return Err(FeaError::InvalidInput(format!("{what} has no faces")));
    }
    for f in faces {
        let Some(b) = model.bodies.get(f.body) else {
            return Err(FeaError::InvalidInput(format!("{what}: body {} does not exist", f.body)));
        };
        if !b.mesh.boundary.iter().any(|x| x.face_id == f.face_id) {
            return Err(FeaError::InvalidInput(format!("{what}: face {} is not on the boundary of body {}", f.face_id, f.body)));
        }
    }
    Ok(())
}

/// Solves a linear static model.
pub fn solve_static(model: &StaticModel) -> Result<StaticResult, FeaError> {
    solve_static_cancellable(model, &AtomicBool::new(false))
}

/// [`solve_static`] that stops with [`FeaError::Cancelled`] soon after `cancel` is set (checked
/// between the stages, every few hundred elements while assembling and before factorizing).
/// With the flag never set the result is identical to [`solve_static`].
pub fn solve_static_cancellable(model: &StaticModel, cancel: &AtomicBool) -> Result<StaticResult, FeaError> {
    solve_scaled(model, &[], cancel).map(|s| s.result)
}

/// A solve with the extra values topology optimisation needs.
pub(crate) struct Solved {
    pub result: StaticResult,
    /// `u_e . K_e u_e` of every element (with its stiffness scale), per body, N mm.
    pub element_energy: Vec<Vec<f64>>,
    /// External work `f . u` of the applied loads, N mm.
    pub compliance: f64,
}

/// [`solve_static_cancellable`] with every element's stiffness (and stress) multiplied by
/// `scales[body][element]`; a body without an entry (or `scales` empty) is unscaled, which
/// leaves its arithmetic identical to the plain solve.
pub(crate) fn solve_scaled(model: &StaticModel, scales: &[Vec<f64>], cancel: &AtomicBool) -> Result<Solved, FeaError> {
    let scale_of = |bi: usize, e: usize| scales.get(bi).and_then(|s| s.get(e)).copied();
    let stop = || if cancel.load(Ordering::Relaxed) { Err(FeaError::Cancelled) } else { Ok(()) };
    stop()?;
    if model.bodies.is_empty() {
        return Err(FeaError::InvalidInput("no bodies".into()));
    }
    for (i, b) in model.bodies.iter().enumerate() {
        if let Some(p) = b.material.problem() {
            return Err(FeaError::InvalidInput(format!("body {i}: {p}")));
        }
        if b.mesh.tets.is_empty() {
            return Err(FeaError::InvalidInput(format!("body {i} has no elements")));
        }
    }
    let layout = Layout::new(&model.bodies);
    let ndof = 3 * layout.nodes;

    // --- Constraints.
    let mut fixed: Vec<Option<f64>> = vec![None; ndof];
    let mut rows: Vec<Row> = Vec::new();
    let mut fixture_nodes: Vec<BTreeSet<usize>> = Vec::new();
    for (fi, fx) in model.fixtures.iter().enumerate() {
        let what = format!("fixture {fi}");
        check_faces(model, &fx.faces, &what)?;
        let mut nodes = BTreeSet::new();
        // Per body: (global node, outward normals of the faces it lies on).
        let mut node_normals: HashMap<usize, Vec<V3>> = HashMap::new();
        let mut body_faces: BTreeMap<usize, Vec<(V3, V3, f64)>> = BTreeMap::new();
        for f in &fx.faces {
            let mesh = &model.bodies[f.body].mesh;
            let off = layout.offsets[f.body];
            for b in mesh.boundary.iter().filter(|b| b.face_id == f.face_id) {
                let n = face_normal(mesh, b);
                let [p, q, r] = b.corners.map(|i| mesh.nodes[i as usize]);
                let area = 0.5 * norm(tri_normal(p, q, r));
                body_faces.entry(f.body).or_default().push((scale(add(add(p, q), r), 1.0 / 3.0), n, area));
                for v in b.nodes() {
                    let g = off + v as usize;
                    nodes.insert(g);
                    let list = node_normals.entry(g).or_default();
                    if !list.iter().any(|m| dot(*m, n) > 0.999) {
                        list.push(n);
                    }
                }
            }
        }
        match fx.kind {
            FixtureKind::Fixed => {
                for &g in &nodes {
                    for k in 0..3 {
                        fixed[3 * g + k] = Some(0.0);
                    }
                }
            }
            FixtureKind::PrescribedDisplacement { displacement_mm } => {
                if displacement_mm.iter().flatten().any(|d| !d.is_finite()) {
                    return Err(FeaError::InvalidInput(format!("{what}: displacement must be finite")));
                }
                for &g in &nodes {
                    for k in 0..3 {
                        if let Some(d) = displacement_mm[k] {
                            fixed[3 * g + k] = Some(d);
                        }
                    }
                }
            }
            FixtureKind::Roller => {
                for &g in &nodes {
                    for n in &node_normals[&g] {
                        rows.push(Row { terms: (0..3).map(|k| (3 * g + k, n[k])).collect(), rhs: 0.0, unilateral: false });
                    }
                }
            }
            FixtureKind::Pinned => {
                for (body, faces) in &body_faces {
                    let (center, axis) = fit_cylinder_axis(faces).ok_or_else(|| {
                        FeaError::InvalidInput(format!("{what}: pinned faces of body {body} are not cylindrical"))
                    })?;
                    let mesh = &model.bodies[*body].mesh;
                    let off = layout.offsets[*body];
                    for &g in nodes.iter().filter(|&&g| g >= off && g < off + mesh.nodes.len()) {
                        let x = mesh.nodes[g - off];
                        let d = sub(x, center);
                        let radial = sub(d, scale(axis, dot(d, axis)));
                        rows.push(Row { terms: (0..3).map(|k| (3 * g + k, axis[k])).collect(), rhs: 0.0, unilateral: false });
                        if norm(radial) > 1e-9 {
                            let r = normalized(radial);
                            rows.push(Row { terms: (0..3).map(|k| (3 * g + k, r[k])).collect(), rhs: 0.0, unilateral: false });
                        }
                    }
                }
            }
        }
        fixture_nodes.push(nodes);
    }
    contact_rows(model, &layout, &mut rows)?;

    check_rigid_modes(model, &layout, &fixed, &rows)?;

    // --- Loads.
    let mut f = vec![0.0; ndof];
    for (li, load) in model.loads.iter().enumerate() {
        let what = format!("load {li}");
        match load {
            Load::Force { faces, direction, magnitude_n } => {
                check_faces(model, faces, &what)?;
                if !magnitude_n.is_finite() {
                    return Err(FeaError::InvalidInput(format!("{what}: magnitude must be finite")));
                }
                let dir = match direction {
                    ForceDirection::Vector(d) => {
                        if !(d.iter().all(|c| c.is_finite()) && norm(*d) > 0.0) {
                            return Err(FeaError::InvalidInput(format!("{what}: direction must be a non-zero vector")));
                        }
                        Some(normalized(*d))
                    }
                    ForceDirection::Normal => None,
                };
                let total_area: f64 = faces.iter().map(|fr| model.bodies[fr.body].mesh.face_area(fr.face_id)).sum();
                let t = magnitude_n / total_area;
                apply_traction(model, &layout, faces, &mut f, |n| match dir {
                    Some(d) => scale(d, t),
                    None => scale(n, -t),
                });
            }
            Load::Pressure { faces, pressure_mpa } => {
                check_faces(model, faces, &what)?;
                if !pressure_mpa.is_finite() {
                    return Err(FeaError::InvalidInput(format!("{what}: pressure must be finite")));
                }
                let p = *pressure_mpa;
                apply_traction(model, &layout, faces, &mut f, |n| scale(n, -p));
            }
            Load::Gravity { acceleration_mm_s2 } => {
                if !acceleration_mm_s2.iter().all(|c| c.is_finite()) {
                    return Err(FeaError::InvalidInput(format!("{what}: acceleration must be finite")));
                }
                for (bi, body) in model.bodies.iter().enumerate() {
                    let mesh = &body.mesh;
                    let quadratic = mesh.order == ElementOrder::Quadratic;
                    let rho = body.material.density_t_mm3;
                    for e in 0..mesh.tets.len() {
                        let w = body_force_weights(&mesh.element_positions(e), quadratic);
                        for (a, node) in mesh.element_nodes(e).into_iter().enumerate() {
                            let g = layout.offsets[bi] + node as usize;
                            for k in 0..3 {
                                f[3 * g + k] += rho * acceleration_mm_s2[k] * w[a];
                            }
                        }
                    }
                }
            }
        }
    }

    // --- Assembly.
    let mut free_index = vec![usize::MAX; ndof];
    let mut nfree = 0;
    for d in 0..ndof {
        if fixed[d].is_none() {
            free_index[d] = nfree;
            nfree += 1;
        }
    }
    if nfree == 0 {
        return Err(FeaError::InvalidInput("every degree of freedom is prescribed".into()));
    }
    stop()?;
    // Node adjacency -> lower-triangular CSC pattern over free DOFs.
    let mut adj: Vec<Vec<u32>> = vec![Vec::new(); layout.nodes];
    for (bi, body) in model.bodies.iter().enumerate() {
        let off = layout.offsets[bi] as u32;
        for e in 0..body.mesh.tets.len() {
            if e % 1024 == 0 {
                stop()?;
            }
            let en = body.mesh.element_nodes(e);
            for &a in &en {
                for &b in &en {
                    adj[(off + a) as usize].push(off + b);
                }
            }
        }
    }
    for r in &rows {
        for &(da, _) in &r.terms {
            for &(db, _) in &r.terms {
                adj[da / 3].push((db / 3) as u32);
            }
        }
    }
    for a in &mut adj {
        a.sort_unstable();
        a.dedup();
    }
    let mut col_ptr = vec![0usize; nfree + 1];
    let mut row_idx: Vec<usize> = Vec::new();
    for d in 0..ndof {
        let j = free_index[d];
        if j == usize::MAX {
            continue;
        }
        for &nb in &adj[d / 3] {
            for k in 0..3 {
                let i = free_index[3 * nb as usize + k];
                if i != usize::MAX && i >= j {
                    row_idx.push(i);
                }
            }
        }
        col_ptr[j + 1] = row_idx.len();
    }
    drop(adj);
    let mut vals = vec![0.0; row_idx.len()];
    let mut rhs = vec![0.0; nfree];
    for d in 0..ndof {
        if free_index[d] != usize::MAX {
            rhs[free_index[d]] += f[d];
        }
    }
    let add_entry = |vals: &mut [f64], rhs: &mut [f64], p: usize, q: usize, k: f64| {
        let (fi, fj) = (free_index[p], free_index[q]);
        if fi == usize::MAX {
            return;
        }
        if fj == usize::MAX {
            rhs[fi] -= k * fixed[q].unwrap_or(0.0);
            return;
        }
        if fi < fj {
            return;
        }
        let range = col_ptr[fj]..col_ptr[fj + 1];
        let pos = range.start + row_idx[range].binary_search(&fi).expect("sparsity pattern");
        vals[pos] += k;
    };
    // Element matrices are computed in parallel a chunk at a time and added in element order,
    // so the sums (and results) do not depend on the thread count.
    for (bi, body) in model.bodies.iter().enumerate() {
        let mesh = &body.mesh;
        let lame = Lame::new(body.material.youngs_modulus_mpa, body.material.poisson_ratio);
        let quadratic = mesh.order == ElementOrder::Quadratic;
        let off = layout.offsets[bi];
        for chunk in element_chunks(mesh.tets.len()) {
            stop()?;
            let kes: Vec<Vec<f64>> = chunk
                .clone()
                .into_par_iter()
                .map(|e| {
                    let mut ke = Vec::new();
                    stiffness(&mesh.element_positions(e), quadratic, lame, &mut ke);
                    if let Some(s) = scale_of(bi, e) {
                        ke.iter_mut().for_each(|v| *v *= s);
                    }
                    ke
                })
                .collect();
            for (e, ke) in chunk.zip(&kes) {
                let dofs: Vec<usize> = mesh.element_nodes(e).iter().flat_map(|&n| (0..3).map(move |k| 3 * (off + n as usize) + k)).collect();
                let nd = dofs.len();
                for (a, &p) in dofs.iter().enumerate() {
                    for (b, &q) in dofs.iter().enumerate() {
                        add_entry(&mut vals, &mut rhs, p, q, ke[a * nd + b]);
                    }
                }
            }
        }
    }
    // Penalty scale from the mean elastic diagonal.
    let mut diag_sum = 0.0;
    for j in 0..nfree {
        diag_sum += vals[col_ptr[j]];
    }
    let alpha = PENALTY * diag_sum / nfree as f64;
    let (elastic_vals, elastic_rhs) = (vals, rhs);

    // --- Solve. Unilateral (separating contact) rows are an active set: start with all of them
    // active, release a row whose penalty force pulls (tension), re-activate a released row
    // whose nodes penetrate, until the set no longer changes.
    let mut active = vec![true; rows.len()];
    let unilateral = rows.iter().any(|r| r.unilateral);
    let mut iteration = 0;
    let u = loop {
        iteration += 1;
        let mut vals = elastic_vals.clone();
        let mut rhs = elastic_rhs.clone();
        for (r, _) in rows.iter().zip(&active).filter(|(_, a)| **a) {
            let n2: f64 = r.terms.iter().map(|t| t.1 * t.1).sum();
            if n2 <= 0.0 {
                continue;
            }
            let a = alpha / n2;
            for &(p, cp) in &r.terms {
                if free_index[p] != usize::MAX {
                    rhs[free_index[p]] += a * cp * r.rhs;
                }
                for &(q, cq) in &r.terms {
                    add_entry(&mut vals, &mut rhs, p, q, a * cp * cq);
                }
            }
        }
        stop()?;
        let symbolic = SymbolicSparseColMatRef::new_checked(nfree, nfree, &col_ptr, None, &row_idx);
        let mat = SparseColMatRef::<usize, f64>::new(symbolic, &vals);
        let llt = mat.sp_cholesky(Side::Lower).map_err(|e| FeaError::Solver(format!("stiffness matrix is not positive definite ({e:?}); check fixtures and contacts")))?;
        let mut x = faer::Col::<f64>::from_fn(nfree, |i| rhs[i]);
        stop()?;
        llt.solve_in_place(x.as_mut());
        for _ in 0..2 {
            stop()?;
            // r = b - K x with the symmetric lower storage.
            let mut r = rhs.clone();
            for j in 0..nfree {
                for p in col_ptr[j]..col_ptr[j + 1] {
                    let i = row_idx[p];
                    let v = vals[p];
                    r[i] -= v * x[j];
                    if i != j {
                        r[j] -= v * x[i];
                    }
                }
            }
            let mut dx = faer::Col::<f64>::from_fn(nfree, |i| r[i]);
            llt.solve_in_place(dx.as_mut());
            for i in 0..nfree {
                x[i] += dx[i];
            }
        }
        let mut u = vec![0.0; ndof];
        for d in 0..ndof {
            u[d] = match free_index[d] {
                usize::MAX => fixed[d].unwrap_or(0.0),
                i => x[i],
            };
        }
        if u.iter().any(|v| !v.is_finite()) {
            return Err(FeaError::Solver("the solution is not finite".into()));
        }
        if !unilateral {
            break u;
        }
        // Gap change of each unilateral row: > 0 opens (the penalty would pull), < 0 closes.
        let mut changed = false;
        for (r, a) in rows.iter().zip(active.iter_mut()).filter(|(r, _)| r.unilateral) {
            let g: f64 = r.terms.iter().map(|&(d, c)| c * u[d]).sum::<f64>() - r.rhs;
            let want = g <= 0.0;
            if want != *a {
                *a = want;
                changed = true;
            }
        }
        if !changed {
            break u;
        }
        if iteration >= MAX_CONTACT_ITERATIONS {
            return Err(FeaError::Solver(format!("separating contact did not settle in {MAX_CONTACT_ITERATIONS} iterations")));
        }
        let active_rows: Vec<Row> = rows.iter().zip(&active).filter(|(_, a)| **a).map(|(r, _)| r.clone()).collect();
        check_rigid_modes(model, &layout, &fixed, &active_rows)
            .map_err(|e| match e {
                FeaError::UnderConstrained(m) => FeaError::UnderConstrained(format!("{m} (after separating contacts lifted off)")),
                e => e,
            })?;
    };

    // --- Results: stresses and elastic nodal forces (reactions).
    let mut ku = vec![0.0; ndof];
    let mut bodies = Vec::with_capacity(model.bodies.len());
    let mut element_energy = Vec::with_capacity(model.bodies.len());
    for (bi, body) in model.bodies.iter().enumerate() {
        let mesh = &body.mesh;
        let lame = Lame::new(body.material.youngs_modulus_mpa, body.material.poisson_ratio);
        let quadratic = mesh.order == ElementOrder::Quadratic;
        let off = layout.offsets[bi];
        let nn = mesh.nodes_per_element();
        let disp: Vec<[f64; 3]> = (0..mesh.nodes.len()).map(|n| [u[3 * (off + n)], u[3 * (off + n) + 1], u[3 * (off + n) + 2]]).collect();
        let mut node_sum = vec![[0.0; 6]; mesh.nodes.len()];
        let mut node_cnt = vec![0u32; mesh.nodes.len()];
        let mut element_stress = Vec::with_capacity(mesh.tets.len());
        let mut energy = Vec::with_capacity(mesh.tets.len());
        for chunk in element_chunks(mesh.tets.len()) {
            stop()?;
            // Per element: centroid stress, stress at each node, elastic nodal forces K u.
            let per: Vec<([f64; 6], Vec<[f64; 6]>, Vec<f64>)> = chunk
                .clone()
                .into_par_iter()
                .map(|e| {
                    let x = mesh.element_positions(e);
                    let ue: Vec<V3> = mesh.element_nodes(e).iter().map(|&n| disp[n as usize]).collect();
                    let s = scale_of(bi, e);
                    let scaled = |mut v: [f64; 6]| {
                        if let Some(s) = s {
                            v.iter_mut().for_each(|c| *c *= s);
                        }
                        v
                    };
                    let centroid = scaled(stress_at(&x, [0.25; 4], quadratic, &ue, lame));
                    let at_nodes = (0..nn).map(|a| scaled(stress_at(&x, node_l(a), quadratic, &ue, lame))).collect();
                    let mut ke = Vec::new();
                    stiffness(&x, quadratic, lame, &mut ke);
                    if let Some(s) = s {
                        ke.iter_mut().for_each(|v| *v *= s);
                    }
                    let nd = 3 * nn;
                    let kue = (0..nd)
                        .map(|a| {
                            let mut s = 0.0;
                            for b in 0..nd {
                                s += ke[a * nd + b] * ue[b / 3][b % 3];
                            }
                            s
                        })
                        .collect();
                    (centroid, at_nodes, kue)
                })
                .collect();
            for (e, (centroid, at_nodes, kue)) in chunk.zip(per) {
                let en = mesh.element_nodes(e);
                element_stress.push(centroid);
                energy.push(kue.iter().enumerate().map(|(a, k)| k * disp[en[a / 3] as usize][a % 3]).sum::<f64>());
                for (a, &n) in en.iter().enumerate() {
                    for c in 0..6 {
                        node_sum[n as usize][c] += at_nodes[a][c];
                    }
                    node_cnt[n as usize] += 1;
                }
                for (a, s) in kue.into_iter().enumerate() {
                    ku[3 * (off + en[a / 3] as usize) + a % 3] += s;
                }
            }
        }
        let node_vm: Vec<f64> = node_sum.iter().zip(&node_cnt).map(|(s, &c)| if c > 0 { von_mises(s.map(|v| v / c as f64)) } else { 0.0 }).collect();
        let element_vm: Vec<f64> = element_stress.iter().map(|s| von_mises(*s)).collect();
        let max_disp = disp.iter().map(|d| norm(*d)).fold(0.0, f64::max);
        let max_vm = element_vm.iter().chain(node_vm.iter()).copied().fold(0.0, f64::max);
        let sf = (max_vm > 0.0 && body.material.yield_strength_mpa > 0.0).then(|| body.material.yield_strength_mpa / max_vm);
        bodies.push(BodyResult {
            displacements_mm: disp,
            node_von_mises_mpa: node_vm,
            element_stress_mpa: element_stress,
            element_von_mises_mpa: element_vm,
            max_displacement_mm: max_disp,
            max_von_mises_mpa: max_vm,
            safety_factor: sf,
        });
        element_energy.push(energy);
    }
    let mut counted = vec![false; layout.nodes];
    let mut fixture_reactions = Vec::with_capacity(fixture_nodes.len());
    let mut total = [0.0; 3];
    for nodes in &fixture_nodes {
        let mut r = [0.0; 3];
        for &g in nodes {
            if counted[g] {
                continue;
            }
            counted[g] = true;
            for k in 0..3 {
                r[k] += ku[3 * g + k] - f[3 * g + k];
            }
        }
        total = add(total, r);
        fixture_reactions.push(r);
    }
    let max_displacement_mm = bodies.iter().map(|b| b.max_displacement_mm).fold(0.0, f64::max);
    let max_von_mises_mpa = bodies.iter().map(|b| b.max_von_mises_mpa).fold(0.0, f64::max);
    let min_safety_factor = bodies.iter().filter_map(|b| b.safety_factor).reduce(f64::min);
    let compliance = f.iter().zip(&u).map(|(f, u)| f * u).sum();
    let result = StaticResult {
        bodies,
        fixture_reactions_n: fixture_reactions,
        total_reaction_n: total,
        max_displacement_mm,
        max_von_mises_mpa,
        min_safety_factor,
        dof_count: nfree,
    };
    Ok(Solved { result, element_energy, compliance })
}

/// Consistent nodal forces of a traction `t(n_out)` (MPa) on the given faces.
fn apply_traction(model: &StaticModel, layout: &Layout, faces: &[FaceRef], f: &mut [f64], traction: impl Fn(V3) -> V3) {
    for fr in faces {
        let mesh = &model.bodies[fr.body].mesh;
        for b in mesh.boundary.iter().filter(|b| b.face_id == fr.face_id) {
            let nodes = b.nodes();
            let x: Vec<V3> = nodes.iter().map(|&n| mesh.nodes[n as usize]).collect();
            for (shape, nrm) in face_points(&x, b.mids.is_some()) {
                let area = norm(nrm);
                if area <= 0.0 {
                    continue;
                }
                let t = traction(normalized(nrm));
                for (a, node) in nodes.iter().enumerate() {
                    let g = layout.offsets[fr.body] + *node as usize;
                    for k in 0..3 {
                        f[3 * g + k] += t[k] * area * shape[a];
                    }
                }
            }
        }
    }
}

/// Axis `(point, unit direction)` of a cylinder from face samples `(centroid, outward normal,
/// area)`: the direction is the one the normals are perpendicular to, the point the least-squares
/// meet of the normal lines.
fn fit_cylinder_axis(faces: &[(V3, V3, f64)]) -> Option<(V3, V3)> {
    let mut m = [0.0; 9];
    for (_, n, a) in faces {
        for i in 0..3 {
            for j in 0..3 {
                m[i * 3 + j] += a * n[i] * n[j];
            }
        }
    }
    let (vals, vecs) = sym_eigen(&m, 3);
    let (imin, &lmin) = vals.iter().enumerate().min_by(|a, b| a.1.total_cmp(b.1))?;
    let lmax = vals.iter().copied().fold(0.0, f64::max);
    // A cylinder spreads its normals over a plane: two comparable eigenvalues, one ~0.
    let mid = vals.iter().copied().sum::<f64>() - lmin - lmax;
    if lmax <= 0.0 || lmin > 1e-3 * lmax || mid < 1e-3 * lmax {
        return None;
    }
    let axis = normalized([vecs[imin], vecs[3 + imin], vecs[6 + imin]]);
    // Minimise sum a |(I - n n^T - axis axis^T)(c - x)|^2, plus pin c's axial position to the
    // mean of the samples.
    let mut a3 = [[0.0; 3]; 3];
    let mut b3 = [0.0; 3];
    let mut wsum = 0.0;
    let mut mean = [0.0; 3];
    for (x, n, a) in faces {
        wsum += a;
        mean = add(mean, scale(*x, *a));
        for i in 0..3 {
            for j in 0..3 {
                let pij = if i == j { 1.0 } else { 0.0 } - n[i] * n[j] - axis[i] * axis[j];
                a3[i][j] += a * pij;
                b3[i] += a * pij * x[j];
            }
        }
    }
    let mean = scale(mean, 1.0 / wsum);
    for i in 0..3 {
        for j in 0..3 {
            a3[i][j] += wsum * axis[i] * axis[j];
        }
        b3[i] += wsum * axis[i] * dot(axis, mean);
    }
    let c = solve3(a3, b3)?;
    Some((c, axis))
}

/// Errors with a description of a free rigid-body motion when the constraints leave one.
fn check_rigid_modes(model: &StaticModel, layout: &Layout, fixed: &[Option<f64>], rows: &[Row]) -> Result<(), FeaError> {
    let nb = model.bodies.len();
    let m = 6 * nb;
    // Body of every node, body centres and sizes.
    let mut body_of = vec![0usize; layout.nodes];
    let mut centre = vec![[0.0; 3]; nb];
    let mut size = vec![1.0; nb];
    for (bi, body) in model.bodies.iter().enumerate() {
        let off = layout.offsets[bi];
        let n = body.mesh.nodes.len();
        body_of[off..off + n].fill(bi);
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in &body.mesh.nodes {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        centre[bi] = scale(add(lo, hi), 0.5);
        size[bi] = (0.5 * norm(sub(hi, lo))).max(1e-9);
    }
    let node_pos = |g: usize| {
        let b = body_of[g];
        model.bodies[b].mesh.nodes[g - layout.offsets[b]]
    };
    // Mode value of global DOF d for local mode k (0..3 translations, 3..6 rotations / size).
    let mode = |d: usize, k: usize| -> f64 {
        let g = d / 3;
        let c = d % 3;
        if k < 3 {
            return if c == k { 1.0 } else { 0.0 };
        }
        let b = body_of[g];
        let r = sub(node_pos(g), centre[b]);
        let mut e = [0.0; 3];
        e[k - 3] = 1.0;
        cross(e, r)[c] / size[b]
    };
    let mut gm = vec![0.0; m * m];
    let mut add_row = |terms: &[(usize, f64)]| {
        let n2: f64 = terms.iter().map(|t| t.1 * t.1).sum();
        if n2 <= 0.0 {
            return;
        }
        let mut v: Vec<(usize, f64)> = Vec::new();
        for &(d, c) in terms {
            let b = body_of[d / 3];
            for k in 0..6 {
                let val = c * mode(d, k);
                if val != 0.0 {
                    match v.iter_mut().find(|x| x.0 == 6 * b + k) {
                        Some(x) => x.1 += val,
                        None => v.push((6 * b + k, val)),
                    }
                }
            }
        }
        for &(i, a) in &v {
            for &(j, b) in &v {
                gm[i * m + j] += a * b / n2;
            }
        }
    };
    for (d, fx) in fixed.iter().enumerate() {
        if fx.is_some() {
            add_row(&[(d, 1.0)]);
        }
    }
    for r in rows {
        add_row(&r.terms);
    }
    let (vals, vecs) = sym_eigen(&gm, m);
    let lmax = vals.iter().copied().fold(0.0, f64::max);
    const AXES: [&str; 3] = ["X", "Y", "Z"];
    let mut free = Vec::new();
    for (i, &l) in vals.iter().enumerate() {
        if l <= 1e-9 * lmax.max(1e-300) || lmax <= 0.0 {
            let v: Vec<f64> = (0..m).map(|r| vecs[r * m + i]).collect();
            let (k, _) = v.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).unwrap();
            let (b, c) = (k / 6, k % 6);
            let what = if c < 3 { format!("translation along {}", AXES[c]) } else { format!("rotation about {}", AXES[c - 3]) };
            free.push(format!("body {b} can move freely ({what})"));
        }
    }
    if free.is_empty() {
        Ok(())
    } else {
        free.sort();
        free.dedup();
        Err(FeaError::UnderConstrained(format!("{}; add fixtures or contacts", free.join(", "))))
    }
}
