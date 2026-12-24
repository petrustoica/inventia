//! Small `f64` 3-vector helpers and exact geometric predicates.

pub(crate) type V3 = [f64; 3];

#[inline]
pub(crate) fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
pub(crate) fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
pub(crate) fn scale(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
pub(crate) fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
pub(crate) fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[inline]
pub(crate) fn norm(a: V3) -> f64 {
    dot(a, a).sqrt()
}

#[inline]
pub(crate) fn dist(a: V3, b: V3) -> f64 {
    norm(sub(a, b))
}

#[inline]
pub(crate) fn dist2(a: V3, b: V3) -> f64 {
    let d = sub(a, b);
    dot(d, d)
}

#[inline]
pub(crate) fn mid(a: V3, b: V3) -> V3 {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1]), 0.5 * (a[2] + b[2])]
}

#[inline]
pub(crate) fn normalized(a: V3) -> V3 {
    let n = norm(a);
    if n > 0.0 { scale(a, 1.0 / n) } else { a }
}

/// `(b - a) x (c - a)`: twice the area vector of triangle `abc`.
#[inline]
pub(crate) fn tri_normal(a: V3, b: V3, c: V3) -> V3 {
    cross(sub(b, a), sub(c, a))
}

/// Six times the signed volume of tetrahedron `abcd` (positive when `d` is on the side of
/// `abc`'s right-hand normal).
#[inline]
pub(crate) fn tet_volume6(a: V3, b: V3, c: V3, d: V3) -> f64 {
    dot(cross(sub(b, a), sub(c, a)), sub(d, a))
}

#[inline]
fn c3(p: V3) -> robust::Coord3D<f64> {
    robust::Coord3D { x: p[0], y: p[1], z: p[2] }
}

/// Exact sign of [`tet_volume6`] (`> 0`: right-handed `abcd`).
#[inline]
pub(crate) fn orient(a: V3, b: V3, c: V3, d: V3) -> f64 {
    // Shewchuk's orient3d is positive when `d` is *below* the counter-clockwise `abc`.
    -robust::orient3d(c3(a), c3(b), c3(c), c3(d))
}

/// Exact: `> 0` when `e` is strictly inside the circumsphere of the right-handed tet `abcd`.
#[inline]
pub(crate) fn in_sphere(a: V3, b: V3, c: V3, d: V3, e: V3) -> f64 {
    // Shewchuk's insphere expects his positive orientation, the mirror of ours.
    -robust::insphere(c3(a), c3(b), c3(c), c3(d), c3(e))
}

/// Circumcenter and radius of triangle `abc` (the smallest sphere through its corners).
pub(crate) fn tri_circumsphere(a: V3, b: V3, c: V3) -> (V3, f64) {
    let ab = sub(b, a);
    let ac = sub(c, a);
    let n = cross(ab, ac);
    let n2 = dot(n, n);
    if n2 <= 0.0 {
        // Degenerate: the longest edge's diametral sphere.
        let (p, q) = [(a, b), (b, c), (c, a)].into_iter().max_by(|x, y| dist2(x.0, x.1).total_cmp(&dist2(y.0, y.1))).unwrap();
        return (mid(p, q), 0.5 * dist(p, q));
    }
    let t = add(scale(cross(n, ab), dot(ac, ac)), scale(cross(ac, n), dot(ab, ab)));
    let off = scale(t, 0.5 / n2);
    (add(a, off), norm(off))
}

/// Closest point on triangle `abc` to `p`, as barycentric weights `(wa, wb, wc)`.
pub(crate) fn closest_on_triangle(p: V3, a: V3, b: V3, c: V3) -> [f64; 3] {
    // Ericson, Real-Time Collision Detection, 5.1.5.
    let ab = sub(b, a);
    let ac = sub(c, a);
    let ap = sub(p, a);
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return [1.0, 0.0, 0.0];
    }
    let bp = sub(p, b);
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return [0.0, 1.0, 0.0];
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return [1.0 - v, v, 0.0];
    }
    let cp = sub(p, c);
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return [0.0, 0.0, 1.0];
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return [1.0 - w, 0.0, w];
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return [0.0, 1.0 - w, w];
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    [1.0 - v - w, v, w]
}

/// Point from barycentric weights.
#[inline]
pub(crate) fn bary_point(w: [f64; 3], a: V3, b: V3, c: V3) -> V3 {
    add(add(scale(a, w[0]), scale(b, w[1])), scale(c, w[2]))
}

/// Eigen-decomposition of a symmetric `n x n` matrix (row-major) by cyclic Jacobi rotations.
/// Returns `(eigenvalues, eigenvectors as columns, row-major)`.
pub(crate) fn sym_eigen(a: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut m = a.to_vec();
    let mut v = vec![0.0; n * n];
    for i in 0..n {
        v[i * n + i] = 1.0;
    }
    for _sweep in 0..100 {
        let mut off = 0.0;
        let mut diag = 0.0;
        for i in 0..n {
            diag += m[i * n + i] * m[i * n + i];
            for j in i + 1..n {
                off += m[i * n + j] * m[i * n + j];
            }
        }
        if off <= 1e-30 * diag.max(1e-300) {
            break;
        }
        for p in 0..n {
            for q in p + 1..n {
                let apq = m[p * n + q];
                if apq.abs() < 1e-300 {
                    continue;
                }
                let app = m[p * n + p];
                let aqq = m[q * n + q];
                let theta = (aqq - app) / (2.0 * apq);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                for k in 0..n {
                    let mkp = m[k * n + p];
                    let mkq = m[k * n + q];
                    m[k * n + p] = c * mkp - s * mkq;
                    m[k * n + q] = s * mkp + c * mkq;
                }
                for k in 0..n {
                    let mpk = m[p * n + k];
                    let mqk = m[q * n + k];
                    m[p * n + k] = c * mpk - s * mqk;
                    m[q * n + k] = s * mpk + c * mqk;
                }
                for k in 0..n {
                    let vkp = v[k * n + p];
                    let vkq = v[k * n + q];
                    v[k * n + p] = c * vkp - s * vkq;
                    v[k * n + q] = s * vkp + c * vkq;
                }
            }
        }
    }
    ((0..n).map(|i| m[i * n + i]).collect(), v)
}

/// Solves the 3x3 system `m x = b` (row-major) by Cramer's rule; `None` when singular.
pub(crate) fn solve3(m: [[f64; 3]; 3], b: V3) -> Option<V3> {
    let det = dot(m[0], cross(m[1], m[2]));
    let scale_ = m.iter().map(|r| norm(*r)).product::<f64>();
    if det.abs() <= 1e-14 * scale_ {
        return None;
    }
    let inv = 1.0 / det;
    // Columns of the inverse are the cross products of the rows.
    let c0 = cross(m[1], m[2]);
    let c1 = cross(m[2], m[0]);
    let c2 = cross(m[0], m[1]);
    Some([
        (c0[0] * b[0] + c1[0] * b[1] + c2[0] * b[2]) * inv,
        (c0[1] * b[0] + c1[1] * b[1] + c2[1] * b[2]) * inv,
        (c0[2] * b[0] + c1[2] * b[1] + c2[2] * b[2]) * inv,
    ])
}

/// Deterministic pseudo-random numbers in `[0, 1)` (SplitMix64), so meshes are reproducible.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in `[-1, 1)`.
    pub(crate) fn sym(&mut self) -> f64 {
        2.0 * self.next_f64() - 1.0
    }
}
