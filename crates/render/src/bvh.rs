//! Compact bounding-volume hierarchy used by viewport picking.
//!
//! One generic builder is shared by three primitive kinds:
//! * triangles of a part mesh (closest-hit / any-hit ray queries),
//! * B-rep edge segments and B-rep vertices (cone queries: a ray whose radius grows
//!   with distance, i.e. a pixel tolerance turned into world space),
//! * assembly instances (top-level structure over world-space AABBs).
//!
//! The tree is built once per unique mesh on a worker thread (`O(n log n)`, median split on
//! the longest centroid axis, leaves of at most [`LEAF_SIZE`] primitives), so the depth is
//! bounded by `log2(n) + 1` and traversal uses a fixed-size stack. Node bounds are `f32`
//! and padded slightly so `f32` rounding can never cull a primitive the exact `f64` test
//! would hit. Empty input produces an empty tree whose queries return nothing.

use inventia_math::DVec3;

/// Maximum primitives per leaf.
pub const LEAF_SIZE: usize = 4;
/// Traversal stack depth. Median splits keep the depth at `ceil(log2(n)) + 1`, so 96
/// covers any `u32`-indexed input with a wide margin.
const STACK_DEPTH: usize = 96;

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BvhNode {
    pub min: [f32; 3],
    pub max: [f32; 3],
    /// Leaf: first entry in `prims`. Internal: index of the left child (right = left + 1).
    pub start: u32,
    /// Number of primitives for a leaf, `0` for an internal node.
    pub count: u32,
}

impl BvhNode {
    #[inline]
    pub fn is_leaf(&self) -> bool {
        self.count > 0
    }
}

/// Axis-aligned bounds used during construction (`f64` so huge coordinates stay exact).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BuildAabb {
    pub min: DVec3,
    pub max: DVec3,
}

impl BuildAabb {
    pub const EMPTY: Self = Self {
        min: DVec3::splat(f64::INFINITY),
        max: DVec3::splat(f64::NEG_INFINITY),
    };

    #[inline]
    pub fn from_points(pts: &[DVec3]) -> Self {
        let mut b = Self::EMPTY;
        for &p in pts {
            b.include(p);
        }
        b
    }

    #[inline]
    pub fn include(&mut self, p: DVec3) {
        self.min = self.min.min(p);
        self.max = self.max.max(p);
    }

    #[inline]
    pub fn merge(&mut self, o: &BuildAabb) {
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        self.min.x <= self.max.x && self.min.y <= self.max.y && self.min.z <= self.max.z
    }

    #[inline]
    pub fn center(&self) -> DVec3 {
        (self.min + self.max) * 0.5
    }
}

#[derive(Clone, Debug, Default)]
pub struct Bvh {
    pub nodes: Vec<BvhNode>,
    /// Primitive indices in leaf order.
    pub prims: Vec<u32>,
}

/// A ray with an optional cone radius `r(t) = radius0 + radius_slope * t`.
#[derive(Copy, Clone, Debug)]
pub struct ConeRay {
    pub origin: DVec3,
    pub dir: DVec3,
    pub radius0: f64,
    pub radius_slope: f64,
}

impl Bvh {
    /// Builds a tree over primitives described by their bounds. Primitives with invalid
    /// (empty / NaN) bounds are skipped, so degenerate input never panics.
    pub fn build(bounds: &[BuildAabb]) -> Self {
        let mut items: Vec<(u32, DVec3)> = bounds
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_valid() && b.min.is_finite() && b.max.is_finite())
            .map(|(i, b)| (i as u32, b.center()))
            .collect();
        if items.is_empty() {
            return Self::default();
        }

        let mut nodes: Vec<BvhNode> = Vec::with_capacity(2 * items.len() / LEAF_SIZE + 2);
        nodes.push(BvhNode { min: [0.0; 3], max: [0.0; 3], start: 0, count: 0 });
        // (node index, range start, range end)
        let mut work: Vec<(usize, usize, usize)> = vec![(0, 0, items.len())];

        while let Some((node_idx, lo, hi)) = work.pop() {
            let mut nb = BuildAabb::EMPTY;
            let mut cb = BuildAabb::EMPTY;
            for &(pi, c) in &items[lo..hi] {
                nb.merge(&bounds[pi as usize]);
                cb.include(c);
            }
            let (min, max) = padded_f32_bounds(&nb);
            let count = hi - lo;
            if count <= LEAF_SIZE {
                nodes[node_idx] = BvhNode { min, max, start: lo as u32, count: count as u32 };
                continue;
            }
            let ext = cb.max - cb.min;
            let axis = if ext.x >= ext.y && ext.x >= ext.z {
                0
            } else if ext.y >= ext.z {
                1
            } else {
                2
            };
            let mid = lo + count / 2;
            items[lo..hi].select_nth_unstable_by(mid - lo, |a, b| a.1[axis].total_cmp(&b.1[axis]));

            let left = nodes.len();
            nodes.push(BvhNode { min: [0.0; 3], max: [0.0; 3], start: 0, count: 0 });
            nodes.push(BvhNode { min: [0.0; 3], max: [0.0; 3], start: 0, count: 0 });
            nodes[node_idx] = BvhNode { min, max, start: left as u32, count: 0 };
            work.push((left, lo, mid));
            work.push((left + 1, mid, hi));
        }

        Self {
            nodes,
            prims: items.into_iter().map(|(i, _)| i).collect(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Root bounds, if any primitive was accepted.
    pub fn root_bounds(&self) -> Option<([f32; 3], [f32; 3])> {
        self.nodes.first().map(|n| (n.min, n.max))
    }

    /// Closest-hit traversal. `hit(prim, best_t)` returns the primitive's ray parameter if
    /// it is hit closer than `best_t`. Returns `(prim, t)` of the nearest hit with
    /// `t < t_max`.
    pub fn closest_hit(
        &self,
        origin: DVec3,
        dir: DVec3,
        t_max: f64,
        mut hit: impl FnMut(u32, f64) -> Option<f64>,
    ) -> Option<(u32, f64)> {
        if self.nodes.is_empty() {
            return None;
        }
        let inv = inv_dir(dir);
        let mut best: Option<(u32, f64)> = None;
        let mut best_t = t_max;
        let mut stack = [0u32; STACK_DEPTH];
        let mut sp = 0usize;
        ray_node(&self.nodes[0], origin, inv, best_t, 0.0)?;
        stack[sp] = 0;
        sp += 1;
        while sp > 0 {
            sp -= 1;
            let node = &self.nodes[stack[sp] as usize];
            if ray_node(node, origin, inv, best_t, 0.0).is_none() {
                continue;
            }
            if node.is_leaf() {
                let s = node.start as usize;
                for &p in &self.prims[s..s + node.count as usize] {
                    if let Some(t) = hit(p, best_t)
                        && t < best_t
                    {
                        best_t = t;
                        best = Some((p, t));
                    }
                }
                continue;
            }
            let l = node.start as usize;
            let tl = ray_node(&self.nodes[l], origin, inv, best_t, 0.0);
            let tr = ray_node(&self.nodes[l + 1], origin, inv, best_t, 0.0);
            // Push the farther child first so the nearer one is popped next.
            match (tl, tr) {
                (Some(a), Some(b)) => {
                    let (near, far) = if a <= b { (l, l + 1) } else { (l + 1, l) };
                    if sp + 2 <= STACK_DEPTH {
                        stack[sp] = far as u32;
                        stack[sp + 1] = near as u32;
                        sp += 2;
                    }
                }
                (Some(_), None) if sp < STACK_DEPTH => {
                    stack[sp] = l as u32;
                    sp += 1;
                }
                (None, Some(_)) if sp < STACK_DEPTH => {
                    stack[sp] = (l + 1) as u32;
                    sp += 1;
                }
                _ => {}
            }
        }
        best
    }

    /// Any-hit traversal: returns `true` as soon as `hit(prim)` reports an intersection.
    pub fn any_hit(&self, origin: DVec3, dir: DVec3, t_max: f64, mut hit: impl FnMut(u32) -> bool) -> bool {
        let mut found = false;
        self.visit_cone(
            &ConeRay { origin, dir, radius0: 0.0, radius_slope: 0.0 },
            t_max,
            |p| {
                if hit(p) {
                    found = true;
                    false
                } else {
                    true
                }
            },
        );
        found
    }

    /// Visits every primitive whose node bounds intersect the cone `ray` (bounds inflated
    /// by the cone radius at the node's far distance, so the test is conservative).
    /// `visit` returns `false` to stop early.
    pub fn visit_cone(&self, ray: &ConeRay, t_max: f64, mut visit: impl FnMut(u32) -> bool) {
        if self.nodes.is_empty() {
            return;
        }
        let inv = inv_dir(ray.dir);
        let mut stack = [0u32; STACK_DEPTH];
        let mut sp = 1usize;
        stack[0] = 0;
        while sp > 0 {
            sp -= 1;
            let node = &self.nodes[stack[sp] as usize];
            let pad = cone_pad(node, ray);
            if ray_node(node, ray.origin, inv, t_max, pad).is_none() {
                continue;
            }
            if node.is_leaf() {
                let s = node.start as usize;
                for &p in &self.prims[s..s + node.count as usize] {
                    if !visit(p) {
                        return;
                    }
                }
                continue;
            }
            if sp + 2 <= STACK_DEPTH {
                stack[sp] = node.start;
                stack[sp + 1] = node.start + 1;
                sp += 2;
            }
        }
    }
}

#[inline]
fn padded_f32_bounds(b: &BuildAabb) -> ([f32; 3], [f32; 3]) {
    let ext = (b.max - b.min).max_element().max(0.0);
    let center_mag = b.min.abs().max(b.max.abs()).max_element();
    // Relative padding covers f32 rounding of both the bounds and the coordinates.
    let pad = ext * 1e-5 + center_mag * 2e-6 + 1e-5;
    let lo = b.min - DVec3::splat(pad);
    let hi = b.max + DVec3::splat(pad);
    (
        [lo.x as f32, lo.y as f32, lo.z as f32],
        [hi.x as f32, hi.y as f32, hi.z as f32],
    )
}

#[inline]
fn inv_dir(d: DVec3) -> DVec3 {
    DVec3::new(safe_inv(d.x), safe_inv(d.y), safe_inv(d.z))
}

#[inline]
fn safe_inv(v: f64) -> f64 {
    if v.abs() < 1e-300 { f64::INFINITY.copysign(if v.is_sign_negative() { -1.0 } else { 1.0 }) } else { 1.0 / v }
}

/// Cone radius at the node's farthest point along the ray (conservative inflation).
#[inline]
fn cone_pad(node: &BvhNode, ray: &ConeRay) -> f64 {
    if ray.radius0 <= 0.0 && ray.radius_slope <= 0.0 {
        return 0.0;
    }
    let mn = DVec3::new(node.min[0] as f64, node.min[1] as f64, node.min[2] as f64);
    let mx = DVec3::new(node.max[0] as f64, node.max[1] as f64, node.max[2] as f64);
    let c = (mn + mx) * 0.5;
    let h = (mx - mn) * 0.5;
    // Ray parameter (in units of `dir`, which need not be unit length for transformed rays).
    let t_far = ((c - ray.origin).dot(ray.dir) + h.dot(ray.dir.abs())) / ray.dir.length_squared().max(1e-300);
    ray.radius0 + ray.radius_slope * t_far.max(0.0)
}

/// Slab test against node bounds inflated by `pad`. Returns the entry distance.
#[inline]
fn ray_node(node: &BvhNode, o: DVec3, inv: DVec3, t_max: f64, pad: f64) -> Option<f64> {
    let mut t0 = 0.0_f64;
    let mut t1 = t_max;
    for a in 0..3 {
        let lo = node.min[a] as f64 - pad;
        let hi = node.max[a] as f64 + pad;
        let (oa, ia) = (o[a], inv[a]);
        if ia.is_infinite() {
            // Ray parallel to this slab: inside or miss.
            if oa < lo || oa > hi {
                return None;
            }
            continue;
        }
        let mut ta = (lo - oa) * ia;
        let mut tb = (hi - oa) * ia;
        if ta > tb {
            std::mem::swap(&mut ta, &mut tb);
        }
        t0 = t0.max(ta);
        t1 = t1.min(tb);
        if t1 < t0 {
            return None;
        }
    }
    Some(t0)
}

/// Möller-Trumbore ray/triangle test (same tolerances as the legacy brute-force picker).
/// `dir` need not be normalized; the returned `t` is in units of `dir`.
#[inline]
pub fn ray_triangle(ro: DVec3, rd: DVec3, v0: DVec3, v1: DVec3, v2: DVec3) -> Option<f64> {
    let e1 = v1 - v0;
    let e2 = v2 - v0;
    let h = rd.cross(e2);
    let a = e1.dot(h);
    if a.abs() < 1e-10 || !a.is_finite() {
        return None;
    }
    let f = 1.0 / a;
    let s = ro - v0;
    let u = f * s.dot(h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = f * rd.dot(q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = f * e2.dot(q);
    (t > 1e-5).then_some(t)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Small deterministic xorshift RNG (no external dependency).
    pub(crate) struct Rng(u64);
    impl Rng {
        pub fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }
        pub fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        pub fn f(&mut self) -> f64 {
            (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
        }
        pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
            lo + (hi - lo) * self.f()
        }
    }

    fn random_tris(rng: &mut Rng, n: usize) -> Vec<[DVec3; 3]> {
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let c = DVec3::new(rng.range(-50.0, 50.0), rng.range(-50.0, 50.0), rng.range(-50.0, 50.0));
            let s = rng.range(0.5, 6.0);
            let mut t = [
                c + DVec3::new(rng.range(-s, s), rng.range(-s, s), rng.range(-s, s)),
                c + DVec3::new(rng.range(-s, s), rng.range(-s, s), rng.range(-s, s)),
                c + DVec3::new(rng.range(-s, s), rng.range(-s, s), rng.range(-s, s)),
            ];
            match i % 17 {
                // Degenerate: collapsed to a point.
                0 => t = [c, c, c],
                // Degenerate: collinear.
                1 => t = [c, c + DVec3::X, c + DVec3::X * 2.0],
                _ => {}
            }
            out.push(t);
        }
        out
    }

    fn build_tri_bvh(tris: &[[DVec3; 3]]) -> Bvh {
        let bounds: Vec<BuildAabb> = tris.iter().map(|t| BuildAabb::from_points(t)).collect();
        Bvh::build(&bounds)
    }

    #[test]
    fn empty_bvh_queries_return_nothing() {
        let b = Bvh::build(&[]);
        assert!(b.is_empty());
        assert!(b.closest_hit(DVec3::ZERO, DVec3::X, f64::INFINITY, |_, _| Some(1.0)).is_none());
        assert!(!b.any_hit(DVec3::ZERO, DVec3::X, f64::INFINITY, |_| true));
        let mut n = 0;
        b.visit_cone(
            &ConeRay { origin: DVec3::ZERO, dir: DVec3::X, radius0: 1.0, radius_slope: 0.1 },
            f64::INFINITY,
            |_| {
                n += 1;
                true
            },
        );
        assert_eq!(n, 0);
        // Invalid bounds are skipped instead of panicking.
        let b = Bvh::build(&[BuildAabb::EMPTY, BuildAabb { min: DVec3::splat(f64::NAN), max: DVec3::ZERO }]);
        assert!(b.is_empty());
    }

    #[test]
    fn closest_hit_matches_brute_force_on_random_meshes() {
        for seed in 1..6u64 {
            let mut rng = Rng::new(seed * 7919);
            let tris = random_tris(&mut rng, 1500);
            let bvh = build_tri_bvh(&tris);
            for _ in 0..400 {
                let o = DVec3::new(rng.range(-90.0, 90.0), rng.range(-90.0, 90.0), rng.range(-90.0, 90.0));
                let target = DVec3::new(rng.range(-40.0, 40.0), rng.range(-40.0, 40.0), rng.range(-40.0, 40.0));
                let d = (target - o).normalize();
                let brute = tris
                    .iter()
                    .enumerate()
                    .filter_map(|(i, t)| ray_triangle(o, d, t[0], t[1], t[2]).map(|h| (i as u32, h)))
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                let fast = bvh.closest_hit(o, d, f64::INFINITY, |p, _| {
                    let t = &tris[p as usize];
                    ray_triangle(o, d, t[0], t[1], t[2])
                });
                match (brute, fast) {
                    (None, None) => {}
                    (Some(b), Some(f)) => assert!((b.1 - f.1).abs() < 1e-9, "t mismatch {b:?} vs {f:?}"),
                    other => panic!("mismatch: {other:?}"),
                }
                let any = bvh.any_hit(o, d, f64::INFINITY, |p| {
                    let t = &tris[p as usize];
                    ray_triangle(o, d, t[0], t[1], t[2]).is_some()
                });
                assert_eq!(any, brute.is_some());
            }
        }
    }

    #[test]
    fn axis_aligned_rays_hit_flat_grids() {
        // Rays exactly parallel to slabs must not be culled (inv dir = +-inf).
        let mut tris = Vec::new();
        for i in 0..20 {
            for j in 0..20 {
                let (x, y) = (i as f64, j as f64);
                tris.push([DVec3::new(x, y, 0.0), DVec3::new(x + 1.0, y, 0.0), DVec3::new(x, y + 1.0, 0.0)]);
                tris.push([DVec3::new(x + 1.0, y, 0.0), DVec3::new(x + 1.0, y + 1.0, 0.0), DVec3::new(x, y + 1.0, 0.0)]);
            }
        }
        let bvh = build_tri_bvh(&tris);
        let o = DVec3::new(7.3, 11.6, 50.0);
        let hit = bvh.closest_hit(o, DVec3::NEG_Z, f64::INFINITY, |p, _| {
            let t = &tris[p as usize];
            ray_triangle(o, DVec3::NEG_Z, t[0], t[1], t[2])
        });
        assert!((hit.expect("grid hit").1 - 50.0).abs() < 1e-9);
    }

    #[test]
    fn cone_visit_is_conservative() {
        let mut rng = Rng::new(42);
        let pts: Vec<DVec3> = (0..3000)
            .map(|_| DVec3::new(rng.range(-100.0, 100.0), rng.range(-100.0, 100.0), rng.range(-100.0, 100.0)))
            .collect();
        let bounds: Vec<BuildAabb> = pts.iter().map(|p| BuildAabb { min: *p, max: *p }).collect();
        let bvh = Bvh::build(&bounds);
        for _ in 0..50 {
            let o = DVec3::new(rng.range(-300.0, 300.0), rng.range(-300.0, 300.0), 400.0);
            let d = (DVec3::new(rng.range(-50.0, 50.0), rng.range(-50.0, 50.0), 0.0) - o).normalize();
            let ray = ConeRay { origin: o, dir: d, radius0: 0.5, radius_slope: 0.01 };
            let mut visited = std::collections::HashSet::new();
            bvh.visit_cone(&ray, f64::INFINITY, |p| {
                visited.insert(p);
                true
            });
            for (i, p) in pts.iter().enumerate() {
                let t = (*p - o).dot(d);
                if t < 0.0 {
                    continue;
                }
                let dist = (*p - (o + d * t)).length();
                if dist <= ray.radius0 + ray.radius_slope * t {
                    assert!(visited.contains(&(i as u32)), "cone query missed a point inside the cone");
                }
            }
        }
    }
}
