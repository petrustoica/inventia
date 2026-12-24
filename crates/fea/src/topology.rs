//! Topology optimisation (generative design, phase 1): minimum compliance for a volume
//! fraction by SIMP on the linear static solver.
//!
//! Every element of the design body has a density `x` in `[0, 1]`; its stiffness is
//! `E (Emin + x^p (1 - Emin))` (modified SIMP, `Emin` = [`MIN_STIFFNESS`]). The physical
//! densities are the design variables passed through a volume-weighted linear-hat density
//! filter (radius `filter_radius_mm`), which removes checkerboards and makes the result
//! mesh-independent. Each iteration solves the static model, takes the compliance
//! sensitivities `-p x^(p-1) (1 - Emin) u_e^T K0_e u_e` back through the filter and updates
//! the design with the optimality-criteria rule (move limit, bisection on the Lagrange
//! multiplier of the volume constraint). Elements touching a keep-out face, a fixture face or a
//! load face of the design body stay solid; other bodies are not designed.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};

use rayon::prelude::*;

use crate::FeaError;
use crate::solver::{FixtureKind, Load, StaticModel, StaticResult, solve_scaled};

/// Stiffness of an empty element relative to the solid material (keeps the system positive
/// definite where material has been removed).
pub const MIN_STIFFNESS: f64 = 1e-6;

/// Settings of [`optimize_topology`].
#[derive(Clone, Debug, PartialEq)]
pub struct TopologySettings {
    /// Index into [`StaticModel::bodies`] of the design space.
    pub design_body: usize,
    /// Boundary face ids of the design body whose elements must stay solid (fixture and load
    /// faces of the design body are kept as well).
    pub keep_faces: Vec<u64>,
    /// Target material volume of the designable elements, as a fraction of their volume,
    /// `(0, 1]`.
    pub volume_fraction: f64,
    /// SIMP penalty `p` (>= 1; 3 is usual).
    pub penalty: f64,
    /// Density filter radius, mm (`None` = the design mesh's element size).
    pub filter_radius_mm: Option<f64>,
    /// Largest density change per iteration, `(0, 1]`.
    pub move_limit: f64,
    /// Static solves at most (each iteration is one solve).
    pub max_iterations: usize,
    /// Converged when no design variable changed by more than this in an update.
    pub tolerance: f64,
    /// Also converged when the compliance changed by less than this fraction over the last
    /// [`COMPLIANCE_WINDOW`] updates (the optimality-criteria tail creeps slowly).
    pub compliance_tolerance: f64,
}

/// Updates over which [`TopologySettings::compliance_tolerance`] is measured.
pub const COMPLIANCE_WINDOW: usize = 5;

impl TopologySettings {
    /// Defaults: no extra keep-out faces, penalty 3, automatic filter, move limit 0.2,
    /// 100 iterations, tolerance 0.01, compliance tolerance 0.001.
    pub fn new(design_body: usize, volume_fraction: f64) -> Self {
        Self {
            design_body,
            keep_faces: Vec::new(),
            volume_fraction,
            penalty: 3.0,
            filter_radius_mm: None,
            move_limit: 0.2,
            max_iterations: 100,
            tolerance: 0.01,
            compliance_tolerance: 1e-3,
        }
    }
}

/// One analysed design of [`optimize_topology`].
#[derive(Clone, Debug, PartialEq)]
pub struct TopologyIteration {
    /// 1-based solve number.
    pub iteration: usize,
    /// External work `f . u` of the loads on this design, N mm.
    pub compliance_nmm: f64,
    /// Material volume of the designable elements over their volume.
    pub volume_fraction: f64,
    /// Largest design-variable change of the update that produced this design (0 for the
    /// first).
    pub change: f64,
}

/// Result of [`optimize_topology`].
#[derive(Clone, Debug, PartialEq)]
pub struct TopologyResult {
    /// Physical density per element of the design body (`TetMesh::tets` order), `[0, 1]`.
    pub element_density: Vec<f64>,
    /// Element densities averaged to the design body's nodes (`TetMesh::nodes` order), for
    /// display.
    pub node_density: Vec<f64>,
    /// Elements held solid (keep-out, fixture and load faces).
    pub kept_elements: Vec<bool>,
    /// Every analysed design, in order; the last one is [`TopologyResult::analysis`].
    pub history: Vec<TopologyIteration>,
    /// `true` when the design change or the compliance change fell below its tolerance within
    /// `max_iterations`.
    pub converged: bool,
    /// The static solution of the final design (stresses already include the density).
    pub analysis: StaticResult,
}

/// Runs the optimisation.
pub fn optimize_topology(model: &StaticModel, settings: &TopologySettings) -> Result<TopologyResult, FeaError> {
    optimize_topology_cancellable(model, settings, &AtomicBool::new(false), &mut |_| {})
}

/// [`optimize_topology`] that stops with [`FeaError::Cancelled`] soon after `cancel` is set
/// and calls `progress` after every analysed design.
pub fn optimize_topology_cancellable(
    model: &StaticModel,
    settings: &TopologySettings,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&TopologyIteration),
) -> Result<TopologyResult, FeaError> {
    let invalid = |m: &str| Err(FeaError::InvalidInput(format!("topology optimisation: {m}")));
    let s = settings;
    let Some(body) = model.bodies.get(s.design_body) else {
        return invalid(&format!("design body {} does not exist", s.design_body));
    };
    if !(s.volume_fraction.is_finite() && s.volume_fraction > 0.0 && s.volume_fraction <= 1.0) {
        return invalid("volume fraction must be in (0, 1]");
    }
    if !(s.penalty.is_finite() && s.penalty >= 1.0) {
        return invalid("penalty must be at least 1");
    }
    if !(s.move_limit.is_finite() && s.move_limit > 0.0 && s.move_limit <= 1.0) {
        return invalid("move limit must be in (0, 1]");
    }
    if !(s.tolerance.is_finite() && s.tolerance > 0.0 && s.compliance_tolerance.is_finite() && s.compliance_tolerance >= 0.0) {
        return invalid("tolerances must be positive");
    }
    if s.max_iterations == 0 {
        return invalid("at least one iteration is needed");
    }
    if model.loads.is_empty() {
        return invalid("the study has no loads");
    }
    if model.loads.iter().any(|l| matches!(l, Load::Gravity { .. })) {
        return invalid("gravity loads depend on the design and are not supported yet");
    }
    if model.fixtures.iter().any(|f| matches!(f.kind, FixtureKind::PrescribedDisplacement { displacement_mm } if displacement_mm.iter().flatten().any(|d| *d != 0.0))) {
        return invalid("non-zero prescribed displacements are not supported yet");
    }
    let mesh = &body.mesh;
    let face_ids: BTreeSet<u64> = mesh.boundary.iter().map(|b| b.face_id).collect();
    if let Some(f) = s.keep_faces.iter().find(|f| !face_ids.contains(f)) {
        return invalid(&format!("keep-out face {f} is not on the boundary of the design body"));
    }
    let radius = s.filter_radius_mm.unwrap_or(mesh.element_size_mm);
    if !(radius.is_finite() && radius > 0.0) {
        return invalid("filter radius must be positive");
    }

    // Kept faces: keep-out, fixture and load faces of the design body.
    let mut keep: BTreeSet<u64> = s.keep_faces.iter().copied().collect();
    let design_faces = |faces: &[crate::solver::FaceRef]| faces.iter().filter(|f| f.body == s.design_body).map(|f| f.face_id).collect::<Vec<_>>();
    for f in &model.fixtures {
        keep.extend(design_faces(&f.faces));
    }
    for l in &model.loads {
        match l {
            Load::Force { faces, .. } | Load::Pressure { faces, .. } => keep.extend(design_faces(faces)),
            Load::Gravity { .. } => {}
        }
    }
    let n = mesh.tets.len();
    let mut kept = vec![false; n];
    for b in mesh.boundary.iter().filter(|b| keep.contains(&b.face_id)) {
        kept[b.element as usize] = true;
    }
    let free: Vec<usize> = (0..n).filter(|&e| !kept[e]).collect();
    if free.is_empty() {
        return invalid("every element of the design body is kept solid");
    }
    let volume: Vec<f64> = free.iter().map(|&e| mesh.element_volume(e)).collect();
    let free_volume: f64 = volume.iter().sum();
    let centroid: Vec<[f64; 3]> = free
        .iter()
        .map(|&e| {
            let p = mesh.tets[e].map(|i| mesh.nodes[i as usize]);
            std::array::from_fn(|k| 0.25 * (p[0][k] + p[1][k] + p[2][k] + p[3][k]))
        })
        .collect();
    let filter = Filter::new(&centroid, &volume, radius);

    let stop = || if cancel.load(Ordering::Relaxed) { Err(FeaError::Cancelled) } else { Ok(()) };
    let p = s.penalty;
    let target = s.volume_fraction * free_volume;
    let mut x = vec![s.volume_fraction; free.len()];
    let mut phys = filter.apply(&x);
    let mut history = Vec::new();
    let mut change = 0.0;
    let mut converged = false;
    let mut scales = vec![Vec::new(); model.bodies.len()];
    let solved = loop {
        stop()?;
        let mut sc = vec![1.0; n];
        for (i, &e) in free.iter().enumerate() {
            sc[e] = MIN_STIFFNESS + phys[i].powf(p) * (1.0 - MIN_STIFFNESS);
        }
        scales[s.design_body] = sc;
        let solved = solve_scaled(model, &scales, cancel)?;
        let it = TopologyIteration {
            iteration: history.len() + 1,
            compliance_nmm: solved.compliance,
            volume_fraction: phys.iter().zip(&volume).map(|(x, v)| x * v).sum::<f64>() / free_volume,
            change,
        };
        progress(&it);
        history.push(it);
        let settled = history.len() > COMPLIANCE_WINDOW && {
            let (now, then) = (history[history.len() - 1].compliance_nmm, history[history.len() - 1 - COMPLIANCE_WINDOW].compliance_nmm);
            (then - now).abs() < s.compliance_tolerance * now.abs()
        };
        if history.len() > 1 && (change < s.tolerance || settled) {
            converged = true;
            break solved;
        }
        if history.len() >= s.max_iterations {
            break solved;
        }
        // Sensitivities with respect to the physical densities, then through the filter.
        let energy = &solved.element_energy[s.design_body];
        let dc_phys: Vec<f64> = free
            .iter()
            .enumerate()
            .map(|(i, &e)| {
                let e0 = energy[e] / scales[s.design_body][e];
                p * phys[i].powf(p - 1.0) * (1.0 - MIN_STIFFNESS) * e0.max(0.0)
            })
            .collect();
        let gain = filter.apply_transposed(&dc_phys);
        let cost = filter.apply_transposed(&volume);
        let gmax = gain.iter().copied().fold(0.0, f64::max);
        let cmax = cost.iter().copied().fold(0.0, f64::max);
        if gmax <= 0.0 || cmax <= 0.0 {
            return Err(FeaError::Solver("topology optimisation: the loads do no work on the design body".into()));
        }
        // Optimality criteria: x_new = x sqrt(gain / (lambda cost)) within the move limit,
        // lambda by bisection so that the filtered design meets the volume.
        let ratio: Vec<f64> = gain.iter().zip(&cost).map(|(g, c)| (g / gmax) / (c / cmax)).collect();
        let m = s.move_limit;
        let update = |lambda: f64| -> Vec<f64> {
            x.iter().zip(&ratio).map(|(&xi, &r)| (xi * (r / lambda).sqrt()).clamp((xi - m).max(0.0), (xi + m).min(1.0))).collect()
        };
        let (mut lo, mut hi) = (0.0f64, 1e9f64);
        let mut next = update(hi);
        for _ in 0..200 {
            if (hi - lo) <= 1e-9 * (hi + lo) {
                break;
            }
            let mid = 0.5 * (lo + hi);
            next = update(mid);
            let vol: f64 = filter.apply(&next).iter().zip(&volume).map(|(x, v)| x * v).sum();
            if vol > target { lo = mid } else { hi = mid }
        }
        change = next.iter().zip(&x).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max);
        x = next;
        phys = filter.apply(&x);
    };

    let mut element_density = vec![1.0; n];
    for (i, &e) in free.iter().enumerate() {
        element_density[e] = phys[i];
    }
    let mut node_sum = vec![0.0; mesh.nodes.len()];
    let mut node_cnt = vec![0u32; mesh.nodes.len()];
    for e in 0..n {
        for v in mesh.element_nodes(e) {
            node_sum[v as usize] += element_density[e];
            node_cnt[v as usize] += 1;
        }
    }
    let node_density = node_sum.iter().zip(&node_cnt).map(|(s, &c)| if c > 0 { s / c as f64 } else { 0.0 }).collect();
    Ok(TopologyResult { element_density, node_density, kept_elements: kept, history, converged, analysis: solved.result })
}

/// Linear-hat density filter over element centroids: `phys_i = sum_j w_ij x_j / sum_j w_ij`
/// with `w_ij = max(0, r - |c_i - c_j|) v_j` (compressed rows).
struct Filter {
    ptr: Vec<usize>,
    idx: Vec<u32>,
    w: Vec<f64>,
    sum: Vec<f64>,
}

impl Filter {
    fn new(centroid: &[[f64; 3]], volume: &[f64], r: f64) -> Self {
        let cell = |c: &[f64; 3]| c.map(|v| (v / r).floor() as i64);
        // Grid lookup only; neighbours are visited in a fixed cell order and element order
        // within a cell, so the weights' order is deterministic.
        let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
        for (i, c) in centroid.iter().enumerate() {
            grid.entry(cell(c)).or_default().push(i as u32);
        }
        let rows: Vec<Vec<(u32, f64)>> = centroid
            .par_iter()
            .map(|ci| {
                let k = cell(ci);
                let mut row = Vec::new();
                for dx in -1..=1 {
                    for dy in -1..=1 {
                        for dz in -1..=1 {
                            let Some(list) = grid.get(&[k[0] + dx, k[1] + dy, k[2] + dz]) else { continue };
                            for &j in list {
                                let cj = centroid[j as usize];
                                let d = ((ci[0] - cj[0]).powi(2) + (ci[1] - cj[1]).powi(2) + (ci[2] - cj[2]).powi(2)).sqrt();
                                if d < r {
                                    row.push((j, (r - d) * volume[j as usize]));
                                }
                            }
                        }
                    }
                }
                row
            })
            .collect();
        let mut ptr = vec![0];
        let (mut idx, mut w, mut sum) = (Vec::new(), Vec::new(), Vec::with_capacity(rows.len()));
        for row in rows {
            sum.push(row.iter().map(|t| t.1).sum());
            for (j, wj) in row {
                idx.push(j);
                w.push(wj);
            }
            ptr.push(idx.len());
        }
        Self { ptr, idx, w, sum }
    }

    fn apply(&self, x: &[f64]) -> Vec<f64> {
        (0..self.sum.len())
            .into_par_iter()
            .map(|i| (self.ptr[i]..self.ptr[i + 1]).map(|k| self.w[k] * x[self.idx[k] as usize]).sum::<f64>() / self.sum[i])
            .collect()
    }

    /// Chain rule of [`Filter::apply`]: `out_j = sum_i w_ij g_i / sum_i`.
    fn apply_transposed(&self, g: &[f64]) -> Vec<f64> {
        let mut out = vec![0.0; g.len()];
        for i in 0..self.sum.len() {
            let gi = g[i] / self.sum[i];
            for k in self.ptr[i]..self.ptr[i + 1] {
                out[self.idx[k] as usize] += self.w[k] * gi;
            }
        }
        out
    }
}
