//! Incremental 2D Delaunay triangulation (Bowyer-Watson) with exact predicates, used to
//! remesh planar surface regions.

use std::collections::HashMap;

const NONE: u32 = u32::MAX;

type P2 = [f64; 2];

#[inline]
fn c2(p: P2) -> robust::Coord<f64> {
    robust::Coord { x: p[0], y: p[1] }
}

/// `> 0` when `c` is left of `a -> b`.
#[inline]
pub(crate) fn orient2(a: P2, b: P2, c: P2) -> f64 {
    robust::orient2d(c2(a), c2(b), c2(c))
}

/// Counter-clockwise triangles of the Delaunay triangulation of `points` (indices into
/// `points`); `None` when the points are degenerate (fewer than 3 or all collinear).
pub(crate) fn triangulate(points: &[P2]) -> Option<Vec<[u32; 3]>> {
    let n = points.len();
    if n < 3 {
        return None;
    }
    let mut lo = points[0];
    let mut hi = points[0];
    for p in points {
        lo = [lo[0].min(p[0]), lo[1].min(p[1])];
        hi = [hi[0].max(p[0]), hi[1].max(p[1])];
    }
    let size = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1e-12);
    let c = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
    let r = 100.0 * size;
    let mut pts = points.to_vec();
    pts.push([c[0] - r, c[1] - r]);
    pts.push([c[0] + 3.0 * r, c[1] - r]);
    pts.push([c[0] - r, c[1] + 3.0 * r]);
    let s = n as u32;
    let mut tri: Vec<[u32; 3]> = vec![[s, s + 1, s + 2]];
    let mut nbr: Vec<[u32; 3]> = vec![[NONE; 3]];
    let mut alive: Vec<bool> = vec![true];
    let mut free: Vec<u32> = Vec::new();
    let mut in_cav: Vec<bool> = vec![false];
    let mut order: Vec<u32> = (0..n as u32).collect();
    // Grid-cell order keeps the walks short.
    let cell = size / (n as f64).sqrt().max(1.0);
    order.sort_by_key(|&i| {
        let p = points[i as usize];
        let gx = ((p[0] - lo[0]) / cell) as i64;
        let gy = ((p[1] - lo[1]) / cell) as i64;
        (gy, if gy % 2 == 0 { gx } else { -gx })
    });
    let mut last = 0u32;
    let mut cavity = Vec::new();
    let mut stack = Vec::new();
    for &pi in &order {
        let p = pts[pi as usize];
        if !alive[last as usize] {
            last = alive.iter().position(|a| *a).unwrap() as u32;
        }
        // Walk.
        let mut t = last;
        let mut steps = 0;
        'walk: loop {
            steps += 1;
            if steps > 4 * tri.len() + 16 {
                t = (0..tri.len()).find(|&k| alive[k] && (0..3).all(|i| orient2(pts[tri[k][(i + 1) % 3] as usize], pts[tri[k][(i + 2) % 3] as usize], p) >= 0.0))? as u32;
                break;
            }
            let v = tri[t as usize];
            for k in 0..3 {
                let i = (k + steps) % 3;
                if orient2(pts[v[(i + 1) % 3] as usize], pts[v[(i + 2) % 3] as usize], p) < 0.0 {
                    let nb = nbr[t as usize][i];
                    if nb != NONE {
                        t = nb;
                        continue 'walk;
                    }
                }
            }
            break;
        }
        cavity.clear();
        stack.clear();
        if in_cav.len() < tri.len() {
            in_cav.resize(tri.len(), false);
        }
        in_cav[t as usize] = true;
        cavity.push(t);
        stack.push(t);
        while let Some(t) = stack.pop() {
            for i in 0..3 {
                let nb = nbr[t as usize][i];
                if nb == NONE || in_cav[nb as usize] {
                    continue;
                }
                let v = tri[nb as usize];
                if robust::incircle(c2(pts[v[0] as usize]), c2(pts[v[1] as usize]), c2(pts[v[2] as usize]), c2(p)) > 0.0 {
                    in_cav[nb as usize] = true;
                    cavity.push(nb);
                    stack.push(nb);
                }
            }
        }
        loop {
            let mut grown = false;
            let mut k = 0;
            while k < cavity.len() {
                let t = cavity[k];
                for i in 0..3 {
                    let nb = nbr[t as usize][i];
                    if nb != NONE && in_cav[nb as usize] {
                        continue;
                    }
                    let v = tri[t as usize];
                    if orient2(pts[v[(i + 1) % 3] as usize], pts[v[(i + 2) % 3] as usize], p) <= 0.0 {
                        if nb == NONE {
                            return None;
                        }
                        in_cav[nb as usize] = true;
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
        let mut edges: Vec<(u32, u32, u32)> = Vec::new();
        for &t in &cavity {
            let v = tri[t as usize];
            for i in 0..3 {
                let nb = nbr[t as usize][i];
                if nb == NONE || !in_cav[nb as usize] {
                    edges.push((v[(i + 1) % 3], v[(i + 2) % 3], nb));
                }
            }
        }
        for &t in &cavity {
            in_cav[t as usize] = false;
            alive[t as usize] = false;
            free.push(t);
        }
        let mut by_vertex: HashMap<u32, (u32, usize)> = HashMap::new();
        for (e0, e1, outside) in edges {
            let nt = if let Some(f) = free.pop() {
                tri[f as usize] = [e0, e1, pi];
                nbr[f as usize] = [NONE; 3];
                alive[f as usize] = true;
                f
            } else {
                tri.push([e0, e1, pi]);
                nbr.push([NONE; 3]);
                alive.push(true);
                (tri.len() - 1) as u32
            };
            if in_cav.len() < tri.len() {
                in_cav.resize(tri.len(), false);
            }
            // Edge opposite `pi` (index 2) is the cavity boundary edge.
            nbr[nt as usize][2] = outside;
            if outside != NONE {
                let ov = tri[outside as usize];
                for j in 0..3 {
                    if ov[j] != e0 && ov[j] != e1 {
                        nbr[outside as usize][j] = nt;
                    }
                }
            }
            // Edge opposite e0 (index 0) is (e1, pi); opposite e1 (index 1) is (pi, e0).
            for (vk, idx) in [(e1, 0usize), (e0, 1usize)] {
                if let Some((ot, oi)) = by_vertex.remove(&vk) {
                    nbr[nt as usize][idx] = ot;
                    nbr[ot as usize][oi] = nt;
                } else {
                    by_vertex.insert(vk, (nt, idx));
                }
            }
            last = nt;
        }
        if !by_vertex.is_empty() {
            return None;
        }
    }
    Some(
        tri.iter()
            .zip(&alive)
            .filter(|(v, a)| **a && v.iter().all(|&x| x < s))
            .map(|(v, _)| *v)
            .collect(),
    )
}
