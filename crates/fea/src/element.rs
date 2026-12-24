//! TET4 / isoparametric TET10 isotropic linear elasticity.
//!
//! Volume coordinates `L0..L3` (`L0 = 1 - xi - eta - zeta`). TET10 nodes: corners 0..3, then
//! mid-edge nodes on [`crate::TET_EDGES`]. Mid-edge nodes on curved faces sit on the exact
//! surface, so TET10 geometry is quadratic: gradients and `det J` are evaluated per point.

use crate::geom::{V3, cross, dot, sub};
use crate::mesh::TET_EDGES;

/// Lame parameters of an isotropic material.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lame {
    pub lambda: f64,
    pub mu: f64,
}

impl Lame {
    pub(crate) fn new(e: f64, nu: f64) -> Self {
        Self { lambda: e * nu / ((1.0 + nu) * (1.0 - 2.0 * nu)), mu: e / (2.0 * (1.0 + nu)) }
    }
}

/// 4-point rule (degree 2), in volume coordinates; each weight is `V / 4`.
const GAUSS_A: f64 = 0.585_410_196_624_968_5;
const GAUSS_B: f64 = 0.138_196_601_125_010_5;
pub(crate) const GAUSS4: [[f64; 4]; 4] = [
    [GAUSS_A, GAUSS_B, GAUSS_B, GAUSS_B],
    [GAUSS_B, GAUSS_A, GAUSS_B, GAUSS_B],
    [GAUSS_B, GAUSS_B, GAUSS_A, GAUSS_B],
    [GAUSS_B, GAUSS_B, GAUSS_B, GAUSS_A],
];

/// Shape functions at volume coordinates `l` (4 or 10 values).
pub(crate) fn shape_values(l: [f64; 4], quadratic: bool) -> [f64; 10] {
    let mut n = [0.0; 10];
    if !quadratic {
        n[..4].copy_from_slice(&l);
        return n;
    }
    for a in 0..4 {
        n[a] = l[a] * (2.0 * l[a] - 1.0);
    }
    for (m, [i, j]) in TET_EDGES.iter().enumerate() {
        n[4 + m] = 4.0 * l[*i] * l[*j];
    }
    n
}

/// Derivatives of the shape functions with respect to the natural coordinates
/// `xi = (L1, L2, L3)` (`L0 = 1 - L1 - L2 - L3`).
fn natural_derivatives(l: [f64; 4], quadratic: bool, out: &mut [V3; 10]) {
    // dN_a / dL_k, then dN / dxi_m = dN / dL_{m+1} - dN / dL_0.
    let mut dl = [[0.0; 4]; 10];
    if quadratic {
        for a in 0..4 {
            dl[a][a] = 4.0 * l[a] - 1.0;
        }
        for (m, [i, j]) in TET_EDGES.iter().enumerate() {
            dl[4 + m][*i] = 4.0 * l[*j];
            dl[4 + m][*j] = 4.0 * l[*i];
        }
    } else {
        for a in 0..4 {
            dl[a][a] = 1.0;
        }
    }
    for a in 0..10 {
        out[a] = [dl[a][1] - dl[a][0], dl[a][2] - dl[a][0], dl[a][3] - dl[a][0]];
    }
}

/// Isoparametric shape-function gradients at volume coordinates `l` of the element with nodes
/// `x` (4 corners, or 4 corners + 6 mid-edge nodes, possibly curved). Returns `det J`
/// (`6 x` the local volume scale; `6 V` for a straight-edged tet).
pub(crate) fn iso_gradients(x: &[V3], l: [f64; 4], quadratic: bool, out: &mut [V3; 10]) -> f64 {
    let nn = if quadratic { 10 } else { 4 };
    let mut dn = [[0.0; 3]; 10];
    natural_derivatives(l, quadratic, &mut dn);
    // J[i][m] = dx_i / dxi_m.
    let mut j = [[0.0; 3]; 3];
    for a in 0..nn {
        for i in 0..3 {
            for m in 0..3 {
                j[i][m] += x[a][i] * dn[a][m];
            }
        }
    }
    let c0 = [j[0][0], j[1][0], j[2][0]];
    let c1 = [j[0][1], j[1][1], j[2][1]];
    let c2 = [j[0][2], j[1][2], j[2][2]];
    let det = dot(c0, cross(c1, c2));
    // Rows of J^-1 (dxi_m / dx) are the cross products of the columns over det.
    let inv = [cross(c1, c2).map(|v| v / det), cross(c2, c0).map(|v| v / det), cross(c0, c1).map(|v| v / det)];
    for a in 0..nn {
        for i in 0..3 {
            out[a][i] = dn[a][0] * inv[0][i] + dn[a][1] * inv[1][i] + dn[a][2] * inv[2][i];
        }
    }
    det
}

/// Integration points of an element: the 4-point rule for TET10, the centroid for TET4.
pub(crate) fn element_points(quadratic: bool) -> &'static [[f64; 4]] {
    if quadratic { &GAUSS4 } else { &[[0.25; 4]] }
}

/// Element stiffness (row-major `3 nn x 3 nn`, DOF `3 a + i`) of the element with nodes `x`.
pub(crate) fn stiffness(x: &[V3], quadratic: bool, lame: Lame, out: &mut Vec<f64>) {
    let nn = if quadratic { 10 } else { 4 };
    let nd = 3 * nn;
    out.clear();
    out.resize(nd * nd, 0.0);
    let points = element_points(quadratic);
    let mut g = [[0.0; 3]; 10];
    for l in points {
        let w = iso_gradients(x, *l, quadratic, &mut g) / (6.0 * points.len() as f64);
        for a in 0..nn {
            for b in 0..nn {
                let gab = dot(g[a], g[b]);
                for i in 0..3 {
                    for j in 0..3 {
                        let mut k = lame.lambda * g[a][i] * g[b][j] + lame.mu * g[a][j] * g[b][i];
                        if i == j {
                            k += lame.mu * gab;
                        }
                        out[(3 * a + i) * nd + 3 * b + j] += w * k;
                    }
                }
            }
        }
    }
}

/// Volume of the element with nodes `x` (exact for curved TET10: degree-3 rule on `det J`).
pub(crate) fn element_volume(x: &[V3], quadratic: bool) -> f64 {
    if !quadratic {
        let [a, b, c, d] = [x[0], x[1], x[2], x[3]];
        return dot(sub(b, a), cross(sub(c, a), sub(d, a))) / 6.0;
    }
    const A: f64 = 0.5;
    const B: f64 = 1.0 / 6.0;
    let mut g = [[0.0; 3]; 10];
    let mut v = -0.8 * iso_gradients(x, [0.25; 4], true, &mut g);
    for l in [[A, B, B, B], [B, A, B, B], [B, B, A, B], [B, B, B, A]] {
        v += 0.45 * iso_gradients(x, l, true, &mut g);
    }
    v / 6.0
}

/// `integral N_a dV` per element node (consistent body-force weights times the volume).
pub(crate) fn body_force_weights(x: &[V3], quadratic: bool) -> [f64; 10] {
    let mut out = [0.0; 10];
    let points = element_points(quadratic);
    let mut g = [[0.0; 3]; 10];
    for l in points {
        let w = iso_gradients(x, *l, quadratic, &mut g) / (6.0 * points.len() as f64);
        let n = shape_values(*l, quadratic);
        for a in 0..10 {
            out[a] += w * n[a];
        }
    }
    out
}

/// Stress `[xx, yy, zz, xy, yz, zx]` at volume coordinates `l` of the element with nodes `x`
/// from nodal displacements `u`.
pub(crate) fn stress_at(x: &[V3], l: [f64; 4], quadratic: bool, u: &[V3], lame: Lame) -> [f64; 6] {
    let nn = if quadratic { 10 } else { 4 };
    let mut g = [[0.0; 3]; 10];
    iso_gradients(x, l, quadratic, &mut g);
    // Displacement gradient H_ij = du_i / dx_j.
    let mut h = [[0.0; 3]; 3];
    for a in 0..nn {
        for i in 0..3 {
            for j in 0..3 {
                h[i][j] += u[a][i] * g[a][j];
            }
        }
    }
    let tr = h[0][0] + h[1][1] + h[2][2];
    let e = |i: usize, j: usize| 0.5 * (h[i][j] + h[j][i]);
    [
        lame.lambda * tr + 2.0 * lame.mu * h[0][0],
        lame.lambda * tr + 2.0 * lame.mu * h[1][1],
        lame.lambda * tr + 2.0 * lame.mu * h[2][2],
        2.0 * lame.mu * e(0, 1),
        2.0 * lame.mu * e(1, 2),
        2.0 * lame.mu * e(2, 0),
    ]
}

/// Minimum `det J` over the corners and integration points (`<= 0` = inverted element).
pub(crate) fn min_jacobian(x: &[V3], quadratic: bool) -> f64 {
    let mut g = [[0.0; 3]; 10];
    let mut m = f64::INFINITY;
    for a in 0..4 {
        m = m.min(iso_gradients(x, node_l(a), quadratic, &mut g));
    }
    for l in element_points(quadratic) {
        m = m.min(iso_gradients(x, *l, quadratic, &mut g));
    }
    m
}

/// Von Mises equivalent of a stress `[xx, yy, zz, xy, yz, zx]`.
pub(crate) fn von_mises(s: [f64; 6]) -> f64 {
    (0.5 * ((s[0] - s[1]).powi(2) + (s[1] - s[2]).powi(2) + (s[2] - s[0]).powi(2)) + 3.0 * (s[3] * s[3] + s[4] * s[4] + s[5] * s[5])).sqrt()
}

/// Volume coordinates of element node `a` (corner or mid-edge).
pub(crate) fn node_l(a: usize) -> [f64; 4] {
    let mut l = [0.0; 4];
    if a < 4 {
        l[a] = 1.0;
    } else {
        let [i, j] = TET_EDGES[a - 4];
        l[i] = 0.5;
        l[j] = 0.5;
    }
    l
}

/// 6-point degree-4 triangle rule: barycentric points and weights (summing to 1).
const TRI6_A: [f64; 3] = [0.108_103_018_168_070, 0.445_948_490_915_965, 0.445_948_490_915_965];
const TRI6_B: [f64; 3] = [0.816_847_572_980_459, 0.091_576_213_509_771, 0.091_576_213_509_771];
const TRI6_WA: f64 = 0.223_381_589_678_011;
const TRI6_WB: f64 = 0.109_951_743_655_322;

/// Integration points of a boundary triangle with nodes `x` (3 corners, or 3 corners + the
/// mid-edge nodes of edges 0-1, 1-2, 2-0, possibly curved): per point the shape values and the
/// outward normal scaled by the point's area weight (`sum |n|` = face area).
pub(crate) fn face_points(x: &[V3], quadratic: bool) -> Vec<(Vec<f64>, V3)> {
    if !quadratic {
        let n = crate::geom::tri_normal(x[0], x[1], x[2]).map(|v| 0.5 * v);
        return vec![(vec![1.0 / 3.0; 3], n)];
    }
    let mut out = Vec::with_capacity(6);
    for (p, w) in [(TRI6_A, TRI6_WA), (TRI6_B, TRI6_WB)] {
        for r in 0..3 {
            let b = [p[r], p[(r + 1) % 3], p[(r + 2) % 3]];
            // dN / dw_k, then d/du = d/dw1 - d/dw0, d/dv = d/dw2 - d/dw0.
            let mut dw = [[0.0; 3]; 6];
            for k in 0..3 {
                dw[k][k] = 4.0 * b[k] - 1.0;
            }
            for (m, (i, j)) in [(0, 1), (1, 2), (2, 0)].into_iter().enumerate() {
                dw[3 + m][i] = 4.0 * b[j];
                dw[3 + m][j] = 4.0 * b[i];
            }
            let mut xu = [0.0; 3];
            let mut xv = [0.0; 3];
            for a in 0..6 {
                let (du, dv) = (dw[a][1] - dw[a][0], dw[a][2] - dw[a][0]);
                for k in 0..3 {
                    xu[k] += du * x[a][k];
                    xv[k] += dv * x[a][k];
                }
            }
            out.push((tri_shape(b, true), cross(xu, xv).map(|v| 0.5 * w * v)));
        }
    }
    out
}

/// Triangle shape functions at barycentric `w`: 3 values (linear) or 6 (quadratic: corners,
/// then mid-edge nodes of edges 0-1, 1-2, 2-0).
pub(crate) fn tri_shape(w: [f64; 3], quadratic: bool) -> Vec<f64> {
    if !quadratic {
        return w.to_vec();
    }
    vec![
        w[0] * (2.0 * w[0] - 1.0),
        w[1] * (2.0 * w[1] - 1.0),
        w[2] * (2.0 * w[2] - 1.0),
        4.0 * w[0] * w[1],
        4.0 * w[1] * w[2],
        4.0 * w[2] * w[0],
    ]
}
