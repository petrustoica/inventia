//! Surface remeshing to the target element size.
//!
//! The input triangles are grouped into planar regions (same face id, coplanar, connected).
//! Region boundaries ("creases") are merged into straight chains between corner vertices and
//! re-sampled at the target size (shared by the two regions on either side, so the result is
//! conforming). Each region is then re-triangulated in its own plane: boundary samples plus a
//! jittered hexagonal lattice of interior points, 2D Delaunay, missing boundary pieces split
//! until present, triangles outside the region dropped. Every new vertex lies on the input
//! surface, so the enclosed volume and the face tags are exactly preserved.

use std::collections::{BTreeMap, HashMap};

use crate::FeaError;
use crate::delaunay2d::{orient2, triangulate};
use crate::geom::{Rng, V3, add, cross, dist, dot, normalized, scale, sub, tri_normal};
use crate::surface::SurfaceMesh;

/// Chain samples are at most this times the width of a neighbouring region apart.
const NARROW_FACTOR: f64 = 1.2;
/// Growth of the local surface element size with the distance from a finer boundary.
const GRADATION: f64 = 0.5;
/// Rounds of 2D Delaunay refinement per region.
const REFINE_ROUNDS: usize = 40;

struct Chain {
    /// Input vertex ids of the two corner ends.
    ends: [u32; 2],
    /// Interior sample parameters in `(0, 1)`, increasing.
    params: Vec<f64>,
    target: f64,
}

/// Remeshed surface: positions, outward triangles, face ids.
pub(crate) fn remesh(clean: &SurfaceMesh, h: f64, targets: &HashMap<u64, f64>) -> Result<SurfaceMesh, FeaError> {
    let pos = &clean.positions;
    let tris = &clean.triangles;
    let nt = tris.len();
    let normals: Vec<V3> = tris.iter().map(|t| normalized(tri_normal(pos[t[0] as usize], pos[t[1] as usize], pos[t[2] as usize]))).collect();
    // Sorted so that chain walks, their jitter seeds and float sums never depend on hash order.
    let mut edges: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
    for (i, t) in tris.iter().enumerate() {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            edges.entry((a.min(b), a.max(b))).or_default().push(i as u32);
        }
    }
    // Regions by union-find over non-crease edges.
    let mut parent: Vec<u32> = (0..nt as u32).collect();
    fn find(p: &mut [u32], mut x: u32) -> u32 {
        while p[x as usize] != x {
            p[x as usize] = p[p[x as usize] as usize];
            x = p[x as usize];
        }
        x
    }
    let coplanar = |a: u32, b: u32| clean.face_ids[a as usize] == clean.face_ids[b as usize] && dot(normals[a as usize], normals[b as usize]) > 1.0 - 1e-10;
    for ts in edges.values() {
        if coplanar(ts[0], ts[1]) {
            let (ra, rb) = (find(&mut parent, ts[0]), find(&mut parent, ts[1]));
            if ra != rb {
                parent[ra as usize] = rb;
            }
        }
    }
    let mut region_of = vec![0usize; nt];
    let mut region_ids: HashMap<u32, usize> = HashMap::new();
    let mut regions: Vec<Vec<u32>> = Vec::new();
    for t in 0..nt {
        let r = find(&mut parent, t as u32);
        let id = *region_ids.entry(r).or_insert_with(|| {
            regions.push(Vec::new());
            regions.len() - 1
        });
        region_of[t] = id;
        regions[id].push(t as u32);
    }
    let region_target: Vec<f64> = regions.iter().map(|ts| targets.get(&clean.face_ids[ts[0] as usize]).copied().unwrap_or(h)).collect();

    // Region width ~ 2 area / perimeter.
    let mut area = vec![0.0; regions.len()];
    let mut perimeter = vec![0.0; regions.len()];
    for (t, tri) in tris.iter().enumerate() {
        area[region_of[t]] += 0.5 * dist(tri_normal(pos[tri[0] as usize], pos[tri[1] as usize], pos[tri[2] as usize]), [0.0; 3]);
    }
    for (&(a, b), ts) in &edges {
        let (r0, r1) = (region_of[ts[0] as usize], region_of[ts[1] as usize]);
        if r0 != r1 {
            let l = dist(pos[a as usize], pos[b as usize]);
            perimeter[r0] += l;
            perimeter[r1] += l;
        }
    }
    let width: Vec<f64> = (0..regions.len()).map(|r| if perimeter[r] > 0.0 { 2.0 * area[r] / perimeter[r] } else { f64::INFINITY }).collect();

    // Crease edges and their region pairs.
    let mut crease_nbrs: BTreeMap<u32, Vec<(u32, [usize; 2])>> = BTreeMap::new();
    for (&(a, b), ts) in &edges {
        let (r0, r1) = (region_of[ts[0] as usize], region_of[ts[1] as usize]);
        if r0 != r1 {
            let pair = [r0.min(r1), r0.max(r1)];
            crease_nbrs.entry(a).or_default().push((b, pair));
            crease_nbrs.entry(b).or_default().push((a, pair));
        }
    }
    let is_corner = |v: u32| -> bool {
        let Some(n) = crease_nbrs.get(&v) else { return true };
        if n.len() != 2 || n[0].1 != n[1].1 {
            return true;
        }
        let p = pos[v as usize];
        let d0 = sub(pos[n[0].0 as usize], p);
        let d1 = sub(pos[n[1].0 as usize], p);
        !(dot(d0, d1) < 0.0 && dist(cross(d0, d1), [0.0; 3]) <= 1e-9 * dist(d0, [0.0; 3]) * dist(d1, [0.0; 3]))
    };
    let mut corner_ids: Vec<u32> = crease_nbrs.keys().copied().filter(|&v| is_corner(v)).collect();
    corner_ids.sort_unstable();
    // Walk chains from corners.
    let mut chains: Vec<Chain> = Vec::new();
    let mut chain_pairs: Vec<[usize; 2]> = Vec::new();
    let mut used: HashMap<(u32, u32), ()> = HashMap::new();
    for &c in &corner_ids {
        for &(first, pair) in &crease_nbrs[&c] {
            if used.contains_key(&(c.min(first), c.max(first))) {
                continue;
            }
            let mut prev = c;
            let mut cur = first;
            used.insert((c.min(first), c.max(first)), ());
            while !is_corner(cur) {
                let next = crease_nbrs[&cur].iter().find(|(x, _)| *x != prev).map(|(x, _)| *x).unwrap();
                used.insert((cur.min(next), cur.max(next)), ());
                prev = cur;
                cur = next;
            }
            // Narrow regions (facets of curved faces) get samples about as far apart as the
            // region is wide, so their triangles stay well shaped.
            let target = region_target[pair[0]].min(region_target[pair[1]]).min(NARROW_FACTOR * width[pair[0]]).min(NARROW_FACTOR * width[pair[1]]);
            let len = dist(pos[c as usize], pos[cur as usize]);
            let n = ((len / target).round() as usize).max(1);
            let mut rng = Rng::new(hash_points(pos[c as usize], pos[cur as usize]));
            let params = (1..n).map(|i| (i as f64 + 0.2 * rng.sym()) / n as f64).collect();
            chains.push(Chain { ends: [c, cur], params, target });
            chain_pairs.push(pair);
        }
    }
    if used.len() != crease_nbrs.values().map(|v| v.len()).sum::<usize>() / 2 {
        return Err(FeaError::Mesher("a closed crease loop without corners".into()));
    }
    let mut region_chains: Vec<Vec<usize>> = vec![Vec::new(); regions.len()];
    for (i, p) in chain_pairs.iter().enumerate() {
        region_chains[p[0]].push(i);
        region_chains[p[1]].push(i);
    }

    for _iteration in 0..30 {
        // Global vertices: corners, then chain samples.
        let mut out = SurfaceMesh::new();
        let mut corner_vid: HashMap<u32, u32> = HashMap::new();
        for &c in &corner_ids {
            corner_vid.insert(c, out.positions.len() as u32);
            out.positions.push(pos[c as usize]);
        }
        let mut chain_vids: Vec<Vec<u32>> = Vec::with_capacity(chains.len());
        for ch in &chains {
            let (a, b) = (pos[ch.ends[0] as usize], pos[ch.ends[1] as usize]);
            let mut v = vec![corner_vid[&ch.ends[0]]];
            for &t in &ch.params {
                v.push(out.positions.len() as u32);
                out.positions.push(add(a, scale(sub(b, a), t)));
            }
            v.push(corner_vid[&ch.ends[1]]);
            chain_vids.push(v);
        }
        let mut splits: Vec<(usize, usize)> = Vec::new();
        for (r, rtris) in regions.iter().enumerate() {
            mesh_region(clean, &normals, rtris, &region_chains[r], &chain_vids, &chains, region_target[r], &mut out, &mut splits)?;
        }
        if splits.is_empty() {
            return Ok(out);
        }
        splits.sort_unstable();
        splits.dedup();
        for (c, k) in splits.into_iter().rev() {
            let ch = &mut chains[c];
            let t0 = if k == 0 { 0.0 } else { ch.params[k - 1] };
            let t1 = if k == ch.params.len() { 1.0 } else { ch.params[k] };
            ch.params.insert(k, 0.5 * (t0 + t1));
            let _ = ch.target;
        }
    }
    Err(FeaError::Mesher("surface regions could not be triangulated".into()))
}

fn hash_points(a: V3, b: V3) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for v in a.iter().chain(b.iter()) {
        h ^= v.to_bits();
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Triangulates one planar region into `out`; records chain pieces missing from its
/// Delaunay triangulation in `splits` (chain index, piece index) instead.
#[allow(clippy::too_many_arguments)]
fn mesh_region(
    clean: &SurfaceMesh,
    normals: &[V3],
    rtris: &[u32],
    rchains: &[usize],
    chain_vids: &[Vec<u32>],
    chains: &[Chain],
    target: f64,
    out: &mut SurfaceMesh,
    splits: &mut Vec<(usize, usize)>,
) -> Result<(), FeaError> {
    let pos = &clean.positions;
    let face_id = clean.face_ids[rtris[0] as usize];
    // Region plane frame with u x v = outward normal.
    let mut n = [0.0; 3];
    for &t in rtris {
        let tri = clean.triangles[t as usize];
        n = add(n, tri_normal(pos[tri[0] as usize], pos[tri[1] as usize], pos[tri[2] as usize]));
    }
    let n = if dot(n, n) > 0.0 { normalized(n) } else { normals[rtris[0] as usize] };
    let origin = pos[clean.triangles[rtris[0] as usize][0] as usize];
    let helper = if n[0].abs() < 0.7 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] };
    let u = normalized(sub(helper, scale(n, dot(helper, n))));
    let v = cross(n, u);
    let to2 = |p: V3| [dot(sub(p, origin), u), dot(sub(p, origin), v)];
    // Input triangles in 2D for inside tests, bucketed.
    let tri2: Vec<[[f64; 2]; 3]> = rtris.iter().map(|&t| clean.triangles[t as usize].map(|i| to2(pos[i as usize]))).collect();
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for t in &tri2 {
        for p in t {
            lo = [lo[0].min(p[0]), lo[1].min(p[1])];
            hi = [hi[0].max(p[0]), hi[1].max(p[1])];
        }
    }
    let cell = target.max(1e-9 * (hi[0] - lo[0] + hi[1] - lo[1]));
    let key = |p: [f64; 2]| [((p[0] - lo[0]) / cell).floor() as i64, ((p[1] - lo[1]) / cell).floor() as i64];
    let mut buckets: HashMap<[i64; 2], Vec<u32>> = HashMap::new();
    for (i, t) in tri2.iter().enumerate() {
        let b0 = key([t[0][0].min(t[1][0]).min(t[2][0]), t[0][1].min(t[1][1]).min(t[2][1])]);
        let b1 = key([t[0][0].max(t[1][0]).max(t[2][0]), t[0][1].max(t[1][1]).max(t[2][1])]);
        for x in b0[0]..=b1[0] {
            for y in b0[1]..=b1[1] {
                buckets.entry([x, y]).or_default().push(i as u32);
            }
        }
    }
    let inside = |p: [f64; 2]| -> bool {
        buckets.get(&key(p)).is_some_and(|l| {
            l.iter().any(|&i| {
                let t = tri2[i as usize];
                orient2(t[0], t[1], p) >= 0.0 && orient2(t[1], t[2], p) >= 0.0 && orient2(t[2], t[0], p) >= 0.0
            })
        })
    };
    // Boundary samples and pieces.
    let mut local: HashMap<u32, u32> = HashMap::new();
    let mut gids: Vec<u32> = Vec::new();
    let mut p2: Vec<[f64; 2]> = Vec::new();
    let mut pieces: Vec<(u32, u32, usize, usize)> = Vec::new();
    for &c in rchains {
        let vids = &chain_vids[c];
        for k in 0..vids.len() - 1 {
            let mut ids = [0u32; 2];
            for (j, g) in [vids[k], vids[k + 1]].into_iter().enumerate() {
                ids[j] = *local.entry(g).or_insert_with(|| {
                    gids.push(g);
                    p2.push(to2(out.positions[g as usize]));
                    (gids.len() - 1) as u32
                });
            }
            pieces.push((ids[0], ids[1], c, k));
        }
    }
    let nb = p2.len();
    let bnd = p2.clone();
    // Interior: jittered hexagonal lattice away from the boundary.
    let mut seg_grid: HashMap<[i64; 2], Vec<usize>> = HashMap::new();
    for (i, &(a, b, _, _)) in pieces.iter().enumerate() {
        let (pa, pb) = (bnd[a as usize], bnd[b as usize]);
        let r = 0.6 * target;
        let b0 = key([pa[0].min(pb[0]) - r, pa[1].min(pb[1]) - r]);
        let b1 = key([pa[0].max(pb[0]) + r, pa[1].max(pb[1]) + r]);
        for x in b0[0]..=b1[0] {
            for y in b0[1]..=b1[1] {
                seg_grid.entry([x, y]).or_default().push(i);
            }
        }
    }
    let near_boundary = |p: [f64; 2]| -> bool {
        seg_grid.get(&key(p)).is_some_and(|l| {
            l.iter().any(|&i| {
                let (a, b, _, _) = pieces[i];
                let (pa, pb) = (bnd[a as usize], bnd[b as usize]);
                let m = [(pa[0] + pb[0]) * 0.5, (pa[1] + pb[1]) * 0.5];
                let half = 0.5 * ((pb[0] - pa[0]).powi(2) + (pb[1] - pa[1]).powi(2)).sqrt();
                let dm = ((p[0] - m[0]).powi(2) + (p[1] - m[1]).powi(2)).sqrt();
                dm < 1.1 * half || seg_dist(p, pa, pb) < 0.55 * target
            })
        })
    };
    let mut piece_grid: HashMap<[i64; 2], Vec<usize>> = HashMap::new();
    for (i, &(a, b, _, _)) in pieces.iter().enumerate() {
        let (pa, pb) = (bnd[a as usize], bnd[b as usize]);
        let b0 = key([pa[0].min(pb[0]), pa[1].min(pb[1])]);
        let b1 = key([pa[0].max(pb[0]), pa[1].max(pb[1])]);
        for x in b0[0]..=b1[0] {
            for y in b0[1]..=b1[1] {
                piece_grid.entry([x, y]).or_default().push(i);
            }
        }
    }
    // Too close to a boundary piece for a point of local size `f`: inside its diametral
    // circle (enlarged) or nearer than `0.4 f` to it.
    let near_boundary_scaled = |p: [f64; 2], f: f64| -> bool {
        let k = key(p);
        (-1..=1).any(|dx| {
            (-1..=1).any(|dy| {
                piece_grid.get(&[k[0] + dx, k[1] + dy]).is_some_and(|l| {
                    l.iter().any(|&i| {
                        let (a, b, _, _) = pieces[i];
                        let (pa, pb) = (bnd[a as usize], bnd[b as usize]);
                        let m = [(pa[0] + pb[0]) * 0.5, (pa[1] + pb[1]) * 0.5];
                        let half = 0.5 * dist2d(pa, pb);
                        dist2d(p, m) < 1.1 * half || seg_dist(p, pa, pb) < 0.4 * f
                    })
                })
            })
        })
    };
    // Local size: the target, but near the boundary no more than the length of the closest
    // boundary pieces plus a gradation, so a fine boundary (narrow neighbours, refined faces)
    // blends into the coarse interior instead of meeting it with slivers.
    let size_at = |p: [f64; 2]| -> f64 {
        let k = key(p);
        let reach = (target / (GRADATION * cell)).ceil() as i64 + 1;
        let mut f = target;
        for x in (k[0] - reach)..=(k[0] + reach) {
            for y in (k[1] - reach)..=(k[1] + reach) {
                if let Some(l) = piece_grid.get(&[x, y]) {
                    for &i in l {
                        let (a, b, _, _) = pieces[i];
                        let (pa, pb) = (bnd[a as usize], bnd[b as usize]);
                        let len = ((pb[0] - pa[0]).powi(2) + (pb[1] - pa[1]).powi(2)).sqrt();
                        f = f.min(len + GRADATION * seg_dist(p, pa, pb));
                    }
                }
            }
        }
        f
    };
    let mut interior: Vec<[f64; 2]> = Vec::new();
    let mut rng = Rng::new(hash_points(origin, n) ^ face_id);
    let dy = target * 3f64.sqrt() / 2.0;
    let ox = 0.313_7 * target;
    let oy = 0.271_3 * dy;
    let rows = ((hi[1] - lo[1]) / dy).ceil() as i64 + 1;
    let cols = ((hi[0] - lo[0]) / target).ceil() as i64 + 1;
    for j in -1..rows {
        for i in -1..cols {
            let shift = if j.rem_euclid(2) == 1 { 0.5 * target } else { 0.0 };
            let p = [lo[0] + ox + shift + i as f64 * target + 0.08 * target * rng.sym(), lo[1] + oy + j as f64 * dy + 0.08 * target * rng.sym()];
            if inside(p) && !near_boundary(p) && size_at(p) >= 0.999 * target {
                interior.push(p);
            }
        }
    }
    p2.extend_from_slice(&interior);
    // Graded zone: 2D Delaunay refinement. Circumcentres (or centroids) of triangles that are
    // large for the local size are inserted, kept apart from every other point and off the
    // boundary pieces' diametral circles (so every piece stays in the triangulation).
    let mut dtris = None;
    for _round in 0..REFINE_ROUNDS {
        let Some(tris) = triangulate(&p2) else { break };
        let mut grid: HashMap<[i64; 2], Vec<u32>> = HashMap::new();
        for (i, p) in p2.iter().enumerate() {
            grid.entry(key(*p)).or_default().push(i as u32);
        }
        let mut added: Vec<[f64; 2]> = Vec::new();
        for t in &tris {
            let [a, b, c] = t.map(|i| p2[i as usize]);
            let cen = [(a[0] + b[0] + c[0]) / 3.0, (a[1] + b[1] + c[1]) / 3.0];
            if !inside(cen) {
                continue;
            }
            let Some((cc, r)) = circumcircle(a, b, c) else { continue };
            if r <= 0.8 * size_at(cen).min(size_at(cc)) {
                continue;
            }
            for q in [cc, cen] {
                if !inside(q) || near_boundary_scaled(q, size_at(q)) {
                    continue;
                }
                let f = size_at(q);
                let k = key(q);
                let clash = |pts: &[[f64; 2]], list: Option<&Vec<u32>>| list.is_some_and(|l| l.iter().any(|&i| dist2d(pts[i as usize], q) < 0.6 * f));
                let near_new = added.iter().any(|&o| dist2d(o, q) < 0.6 * f);
                if near_new || (-1..=1).any(|dx| (-1..=1).any(|dy| clash(&p2, grid.get(&[k[0] + dx, k[1] + dy])))) {
                    continue;
                }
                added.push(q);
                break;
            }
        }
        if added.is_empty() {
            dtris = Some(tris);
            break;
        }
        p2.extend_from_slice(&added);
    }
    let dtris = match dtris {
        Some(t) => t,
        None => triangulate(&p2).ok_or_else(|| FeaError::Mesher(format!("face {face_id}: planar region could not be triangulated")))?,
    };
    let mut dedges: HashMap<(u32, u32), ()> = HashMap::with_capacity(dtris.len() * 3);
    for t in &dtris {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            dedges.insert((a.min(b), a.max(b)), ());
        }
    }
    let before = splits.len();
    for &(a, b, c, k) in &pieces {
        if !dedges.contains_key(&(a.min(b), a.max(b))) {
            splits.push((c, k));
        }
    }
    let _ = chains;
    if splits.len() > before {
        return Ok(());
    }
    // Interior points become global vertices.
    let mut gid_of: Vec<u32> = gids.clone();
    for p in &p2[nb..] {
        gid_of.push(out.positions.len() as u32);
        out.positions.push(add(origin, add(scale(u, p[0]), scale(v, p[1]))));
    }
    for t in dtris {
        let [a, b, c] = t.map(|i| p2[i as usize]);
        let cen = [(a[0] + b[0] + c[0]) / 3.0, (a[1] + b[1] + c[1]) / 3.0];
        if inside(cen) {
            out.triangles.push(t.map(|i| gid_of[i as usize]));
            out.face_ids.push(face_id);
        }
    }
    Ok(())
}

fn dist2d(a: [f64; 2], b: [f64; 2]) -> f64 {
    ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt()
}

/// Circumcentre and radius of a 2D triangle (`None` when degenerate).
fn circumcircle(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> Option<([f64; 2], f64)> {
    let (bx, by) = (b[0] - a[0], b[1] - a[1]);
    let (cx, cy) = (c[0] - a[0], c[1] - a[1]);
    let d = 2.0 * (bx * cy - by * cx);
    if d == 0.0 {
        return None;
    }
    let (b2, c2) = (bx * bx + by * by, cx * cx + cy * cy);
    let ux = (cy * b2 - by * c2) / d;
    let uy = (bx * c2 - cx * b2) / d;
    Some(([a[0] + ux, a[1] + uy], (ux * ux + uy * uy).sqrt()))
}

fn seg_dist(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let ap = [p[0] - a[0], p[1] - a[1]];
    let l2 = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if l2 > 0.0 { ((ap[0] * ab[0] + ap[1] * ab[1]) / l2).clamp(0.0, 1.0) } else { 0.0 };
    let d = [ap[0] - t * ab[0], ap[1] - t * ab[1]];
    (d[0] * d[0] + d[1] * d[1]).sqrt()
}
