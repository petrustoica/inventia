//! Incremental 3D Delaunay tetrahedralization (Bowyer-Watson) with exact predicates.
//!
//! Points are inserted in Morton order; each insertion walks to the containing tetrahedron,
//! grows the cavity of tetrahedra whose circumsphere strictly contains the point, enlarges it
//! until every cavity boundary face sees the point strictly (so no flat tetrahedra are ever
//! created, even for co-spherical input), and re-fans the cavity from the point.

use std::collections::HashMap;

use crate::FeaError;
use crate::geom::{V3, in_sphere, orient};

pub(crate) const NONE: u32 = u32::MAX;

/// Outward-oriented faces: `FACES[i]` is the face opposite local vertex `i`.
pub(crate) const FACES: [[usize; 3]; 4] = [[1, 2, 3], [0, 3, 2], [0, 1, 3], [0, 2, 1]];

pub(crate) struct Delaunay {
    /// Input points followed by the 4 bounding ("super") vertices.
    pub pts: Vec<V3>,
    pub n_input: usize,
    pub tets: Vec<[u32; 4]>,
    /// `nbr[t][i]`: the tetrahedron across the face opposite vertex `i` (`NONE` on the hull).
    pub nbr: Vec<[u32; 4]>,
    pub alive: Vec<bool>,
}

impl Delaunay {
    pub(crate) fn is_super(&self, v: u32) -> bool {
        v as usize >= self.n_input
    }

    fn new_tet(&mut self, free: &mut Vec<u32>, v: [u32; 4]) -> u32 {
        if let Some(t) = free.pop() {
            self.tets[t as usize] = v;
            self.nbr[t as usize] = [NONE; 4];
            self.alive[t as usize] = true;
            t
        } else {
            self.tets.push(v);
            self.nbr.push([NONE; 4]);
            self.alive.push(true);
            (self.tets.len() - 1) as u32
        }
    }

    fn with_vertex(&self, t: u32, i: usize, p: V3) -> f64 {
        let v = self.tets[t as usize];
        let mut q = [self.pts[v[0] as usize], self.pts[v[1] as usize], self.pts[v[2] as usize], self.pts[v[3] as usize]];
        q[i] = p;
        orient(q[0], q[1], q[2], q[3])
    }

    fn contains_strict_sphere(&self, t: u32, p: V3) -> bool {
        let v = self.tets[t as usize];
        in_sphere(self.pts[v[0] as usize], self.pts[v[1] as usize], self.pts[v[2] as usize], self.pts[v[3] as usize], p) > 0.0
    }

    /// Walks from `start` to a tetrahedron containing `p` (closed).
    fn locate(&self, start: u32, p: V3, rng: &mut u64) -> u32 {
        let mut t = start;
        let max_steps = 4 * self.tets.len() + 64;
        'walk: for _ in 0..max_steps {
            *rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let off = (*rng >> 33) as usize;
            for k in 0..4 {
                let i = (k + off) & 3;
                if self.with_vertex(t, i, p) < 0.0 {
                    let n = self.nbr[t as usize][i];
                    if n != NONE {
                        t = n;
                        continue 'walk;
                    }
                }
            }
            return t;
        }
        // Fallback: exhaustive search.
        for (i, alive) in self.alive.iter().enumerate() {
            if *alive && (0..4).all(|k| self.with_vertex(i as u32, k, p) >= 0.0) {
                return i as u32;
            }
        }
        start
    }
}

fn morton(p: V3, lo: V3, inv: f64) -> u64 {
    let mut code = 0u64;
    let q = [(((p[0] - lo[0]) * inv) as u64).min(1023), (((p[1] - lo[1]) * inv) as u64).min(1023), (((p[2] - lo[2]) * inv) as u64).min(1023)];
    for bit in 0..10 {
        for (axis, v) in q.iter().enumerate() {
            code |= ((v >> bit) & 1) << (3 * bit + axis);
        }
    }
    code
}

/// Delaunay tetrahedralization of distinct `points`.
pub(crate) fn tetrahedralize(points: &[V3]) -> Result<Delaunay, FeaError> {
    let n = points.len();
    if n < 4 {
        return Err(FeaError::Mesher("fewer than 4 points to tetrahedralize".into()));
    }
    let mut lo = points[0];
    let mut hi = points[0];
    for p in points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let size = (0..3).map(|k| hi[k] - lo[k]).fold(0.0, f64::max).max(1e-9);
    let c = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5, (lo[2] + hi[2]) * 0.5];
    let r = 50.0 * size;
    let mut pts = points.to_vec();
    // A right-handed bounding tetrahedron far around the points.
    pts.push([c[0] - r, c[1] - r, c[2] - r]);
    pts.push([c[0] + 3.0 * r, c[1] - r, c[2] - r]);
    pts.push([c[0] - r, c[1] + 3.0 * r, c[2] - r]);
    pts.push([c[0] - r, c[1] - r, c[2] + 3.0 * r]);
    let s = n as u32;
    let mut dt = Delaunay { pts, n_input: n, tets: Vec::new(), nbr: Vec::new(), alive: Vec::new() };
    let mut free = Vec::new();
    dt.new_tet(&mut free, [s, s + 1, s + 2, s + 3]);

    let inv = 1023.0 / size;
    let mut order: Vec<u32> = (0..n as u32).collect();
    order.sort_by_key(|&i| morton(points[i as usize], lo, inv));

    let mut rng = 0x1234_5678u64;
    let mut last = 0u32;
    let mut cavity: Vec<u32> = Vec::new();
    let mut in_cavity: Vec<bool> = vec![false; 1];
    let mut stack: Vec<u32> = Vec::new();
    let mut boundary: Vec<(u32, usize)> = Vec::new();
    let mut edge_link: HashMap<(u32, u32), (u32, usize)> = HashMap::new();

    for &pi in &order {
        let p = dt.pts[pi as usize];
        if !dt.alive[last as usize] {
            last = (0..dt.alive.len()).find(|&i| dt.alive[i]).unwrap() as u32;
        }
        let t0 = dt.locate(last, p, &mut rng);
        // Grow the Delaunay cavity.
        cavity.clear();
        stack.clear();
        if in_cavity.len() < dt.tets.len() {
            in_cavity.resize(dt.tets.len(), false);
        }
        in_cavity[t0 as usize] = true;
        cavity.push(t0);
        stack.push(t0);
        while let Some(t) = stack.pop() {
            for i in 0..4 {
                let nb = dt.nbr[t as usize][i];
                if nb != NONE && !in_cavity[nb as usize] && dt.contains_strict_sphere(nb, p) {
                    in_cavity[nb as usize] = true;
                    cavity.push(nb);
                    stack.push(nb);
                }
            }
        }
        // Enlarge until every boundary face sees `p` strictly.
        loop {
            let mut grown = false;
            let mut k = 0;
            while k < cavity.len() {
                let t = cavity[k];
                for i in 0..4 {
                    let nb = dt.nbr[t as usize][i];
                    if (nb == NONE || !in_cavity[nb as usize]) && dt.with_vertex(t, i, p) <= 0.0 {
                        if nb == NONE {
                            return Err(FeaError::Mesher("point outside the bounding tetrahedron".into()));
                        }
                        in_cavity[nb as usize] = true;
                        cavity.push(nb);
                        grown = true;
                    }
                }
                k += 1;
            }
            if !grown {
                break;
            }
        }
        boundary.clear();
        for &t in &cavity {
            for i in 0..4 {
                let nb = dt.nbr[t as usize][i];
                if nb == NONE || !in_cavity[nb as usize] {
                    boundary.push((t, i));
                }
            }
        }
        // Remember the outside links before freeing the cavity.
        let links: Vec<([u32; 4], usize, u32)> = boundary.iter().map(|&(t, i)| (dt.tets[t as usize], i, dt.nbr[t as usize][i])).collect();
        for &t in &cavity {
            in_cavity[t as usize] = false;
            dt.alive[t as usize] = false;
            free.push(t);
        }
        edge_link.clear();
        for (v, i, outside) in links {
            let mut w = v;
            w[i] = pi;
            let nt = dt.new_tet(&mut free, w);
            if in_cavity.len() < dt.tets.len() {
                in_cavity.resize(dt.tets.len(), false);
            }
            dt.nbr[nt as usize][i] = outside;
            if outside != NONE {
                // The outside tet's face shares the three vertices of `w` other than `pi`.
                let ov = dt.tets[outside as usize];
                for j in 0..4 {
                    if !w.contains(&ov[j]) {
                        dt.nbr[outside as usize][j] = nt;
                    }
                }
            }
            for j in 0..4 {
                if j == i {
                    continue;
                }
                let mut key = [NONE; 2];
                let mut m = 0;
                for (k, &vk) in w.iter().enumerate() {
                    if k != i && k != j {
                        key[m] = vk;
                        m += 1;
                    }
                }
                let key = (key[0].min(key[1]), key[0].max(key[1]));
                if let Some((other, oj)) = edge_link.remove(&key) {
                    dt.nbr[nt as usize][j] = other;
                    dt.nbr[other as usize][oj] = nt;
                } else {
                    edge_link.insert(key, (nt, j));
                }
            }
            last = nt;
        }
        if !edge_link.is_empty() {
            return Err(FeaError::Mesher("Delaunay cavity was not a closed ball".into()));
        }
    }
    Ok(dt)
}
