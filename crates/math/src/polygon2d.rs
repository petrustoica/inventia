#![forbid(unsafe_code)]

use crate::sketch_types::{SketchConstraint, SketchCurve};
use std::collections::{HashMap, HashSet};
use glam::DVec2;
use serde::{Deserialize, Serialize};

pub use crate::exact_wire::{ExactWireSeg2D, fit_exact_wire_loop};
pub use crate::polygon_tri::{
    bridge_valid, bridge_valid_with_all_holes, interior_edge_probe, point_in_polygon, polygon_centroid,
    remove_adjacent_duplicates, signed_polygon_area, triangulate_ccw_polygon,
};

#[derive(Clone, Debug, PartialEq)]
pub struct ClassifiedLoops {
    pub loops_ccw: Vec<Vec<DVec2>>,
    pub parent_loop: Vec<i32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SketchRegion {
    pub index: u32,
    pub outer_ccw: Vec<DVec2>,
    pub holes_ccw: Vec<Vec<DVec2>>,
    pub area_mm2: f64,
    pub centroid_uv: DVec2,
}

const WELD_TOL_MM: f64 = 5e-2;
const MIN_FACE_AREA_MM2: f64 = 1e-3;
const SNAP_TOL_MM: f64 = 0.15;
const ARRANGEMENT_ROUNDS: usize = 4;

pub fn extract_planar_loops(points: &[DVec2], segments: &[(usize, usize)]) -> ClassifiedLoops {
    if points.len() < 3 || segments.len() < 3 {
        return ClassifiedLoops { loops_ccw: Vec::new(), parent_loop: Vec::new() };
    }
    let mut welded: Vec<DVec2> = Vec::with_capacity(points.len());
    let mut remap = vec![0usize; points.len()];
    for (i, &p) in points.iter().enumerate() {
        if let Some(pos) = welded.iter().position(|&q| (q - p).length_squared() <= WELD_TOL_MM * WELD_TOL_MM) {
            remap[i] = pos;
        } else {
            remap[i] = welded.len();
            welded.push(p);
        }
    }

    let mut undirected: Vec<(usize, usize)> = Vec::with_capacity(segments.len());
    for &(s, e) in segments {
        if s >= points.len() || e >= points.len() { continue; }
        let (a, b) = (remap[s], remap[e]);
        if a == b { continue; }
        let key = if a < b { (a, b) } else { (b, a) };
        if !undirected.contains(&key) { undirected.push(key); }
    }

    let nv = welded.len();
    let mut active = vec![true; undirected.len()];
    loop {
        let mut deg = vec![0usize; nv];
        for (ei, &(a, b)) in undirected.iter().enumerate() {
            if active[ei] { deg[a] += 1; deg[b] += 1; }
        }
        let mut pruned = false;
        for (ei, &(a, b)) in undirected.iter().enumerate() {
            if active[ei] && (deg[a] < 2 || deg[b] < 2) { active[ei] = false; pruned = true; }
        }
        if !pruned { break; }
    }

    let mut half_edges: Vec<(usize, usize)> = Vec::new();
    let mut outgoing: Vec<Vec<usize>> = vec![Vec::new(); nv];
    for (ei, &(a, b)) in undirected.iter().enumerate() {
        if !active[ei] { continue; }
        let (he_ab, he_ba) = (half_edges.len(), half_edges.len() + 1);
        half_edges.extend([(a, b), (b, a)]);
        outgoing[a].push(he_ab);
        outgoing[b].push(he_ba);
    }
    if half_edges.is_empty() {
        return ClassifiedLoops { loops_ccw: Vec::new(), parent_loop: Vec::new() };
    }

    for (v, outs) in outgoing.iter_mut().enumerate() {
        let pv = welded[v];
        outs.sort_by(|&h1, &h2| {
            let (d1, d2) = (welded[half_edges[h1].1] - pv, welded[half_edges[h2].1] - pv);
            d1.y.atan2(d1.x).total_cmp(&d2.y.atan2(d2.x))
        });
    }

    let mut visited = vec![false; half_edges.len()];
    let mut raw_faces: Vec<(f64, Vec<DVec2>)> = Vec::new();
    for start_he in 0..half_edges.len() {
        if visited[start_he] { continue; }
        let (mut cur, mut poly, mut valid) = (start_he, Vec::new(), true);
        while !visited[cur] {
            visited[cur] = true;
            let (u, v) = half_edges[cur];
            poly.push(welded[u]);
            let (twin, outs) = (cur ^ 1, &outgoing[v]);
            let deg = outs.len();
            if let Some(pos) = outs.iter().position(|&h| h == twin) {
                cur = outs[(pos + deg - 1) % deg];
            } else { valid = false; break; }
            if poly.len() > half_edges.len() + 2 { valid = false; break; }
        }
        if valid && cur == start_he && poly.len() >= 3 {
            let clean = remove_adjacent_duplicates(&poly);
            if clean.len() >= 3 {
                let area = signed_polygon_area(&clean);
                if area > MIN_FACE_AREA_MM2 { raw_faces.push((area, clean)); }
            }
        }
    }

    raw_faces.sort_by(|a, b| b.0.total_cmp(&a.0));
    let loops_ccw: Vec<Vec<DVec2>> = raw_faces.into_iter().map(|(_, p)| p).collect();
    let n_loops = loops_ccw.len();
    let mut parent_loop = vec![-1i32; n_loops];
    for i in 0..n_loops {
        let sample = interior_edge_probe(&loops_ccw[i]);
        let mut count = 0;
        let mut last_c = None;
        for (j, o_loop) in loops_ccw.iter().enumerate().take(i) {
            if point_in_polygon(sample, o_loop) { count += 1; last_c = Some(j); }
        }
        if count % 2 == 1 && let Some(parent) = last_c { parent_loop[i] = parent as i32; }
    }
    ClassifiedLoops { loops_ccw, parent_loop }
}

pub fn extract_sketch_regions(
    points: &[DVec2],
    curves: &[SketchCurve],
) -> (ClassifiedLoops, Vec<SketchRegion>) {
    extract_sketch_regions_full(points, curves, &[], &[])
}

pub fn extract_sketch_regions_filtered(
    points: &[DVec2],
    curves: &[SketchCurve],
    construction_curves: &[u32],
) -> (ClassifiedLoops, Vec<SketchRegion>) {
    extract_sketch_regions_full(points, curves, construction_curves, &[])
}

pub fn extract_sketch_regions_full(
    points: &[DVec2],
    curves: &[SketchCurve],
    construction_curves: &[u32],
    constraints: &[SketchConstraint],
) -> (ClassifiedLoops, Vec<SketchRegion>) {
    if curves.is_empty() {
        return (ClassifiedLoops { loops_ccw: Vec::new(), parent_loop: Vec::new() }, Vec::new());
    }

    let mut pts_snapped = points.to_vec();
    if !constraints.is_empty() && !points.is_empty() {
        let n = points.len();
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        fn union(p: &mut [usize], a: usize, b: usize) {
            let root_a = find(p, a);
            let root_b = find(p, b);
            if root_a != root_b {
                p[root_b] = root_a;
            }
        }
        for c in constraints {
            if let SketchConstraint::Coincident { p0, p1 } = *c
                && p0 < n && p1 < n
            {
                union(&mut parent, p0, p1);
            }
        }
        let mut groups: Vec<Vec<usize>> = vec![Vec::new(); n];
        for i in 0..n {
            let root = find(&mut parent, i);
            groups[root].push(i);
        }
        for g in groups {
            if g.len() > 1 {
                let mut avg = DVec2::ZERO;
                for &idx in &g {
                    avg += points[idx];
                }
                avg /= g.len() as f64;
                for &idx in &g {
                    pts_snapped[idx] = avg;
                }
            }
        }
    }

    let mut raw_segs: Vec<(DVec2, DVec2)> = Vec::new();
    for curve in curves {
        if construction_curves.contains(&curve.id()) { continue; }
        match *curve {
            SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                if s < pts_snapped.len() && e < pts_snapped.len() && s != e {
                    raw_segs.push((pts_snapped[s], pts_snapped[e]));
                }
            }
            SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                if c < pts_snapped.len() && r > 1e-4 {
                    let center = pts_snapped[c];
                    let mut prev = center + DVec2::new(r, 0.0);
                    for k in 1..=64 {
                        let th = 2.0 * std::f64::consts::PI * (k as f64) / 64.0;
                        let cur = center + DVec2::new(th.cos(), th.sin()) * r;
                        raw_segs.push((prev, cur));
                        prev = cur;
                    }
                }
            }
            SketchCurve::Arc { .. } | SketchCurve::Spline { .. } => {
                let poly = curve.sample_polyline(&pts_snapped, 64);
                for w in poly.windows(2) { raw_segs.push((w[0], w[1])); }
            }
        }
    }
    if raw_segs.is_empty() {
        return (ClassifiedLoops { loops_ccw: Vec::new(), parent_loop: Vec::new() }, Vec::new());
    }

    let (all_points, all_segs) = planar_arrangement(&raw_segs);

    let classified = extract_planar_loops(&all_points, &all_segs);
    let n_loops = classified.loops_ccw.len();
    let parent_of: Vec<Option<usize>> = (0..n_loops).map(|j| {
        let sample = interior_edge_probe(&classified.loops_ccw[j]);
        (0..j).rev().find(|&k| point_in_polygon(sample, &classified.loops_ccw[k]))
    }).collect();

    let mut regions = Vec::with_capacity(n_loops);
    for i in 0..n_loops {
        let outer = &classified.loops_ccw[i];
        let (outer_a, outer_c) = polygon_centroid(outer);
        let mut holes_ccw = Vec::new();
        let (mut hole_a_sum, mut hole_w_sum) = (0.0, DVec2::ZERO);

        for (j, &parent) in parent_of.iter().enumerate().skip(i + 1) {
            if parent == Some(i) {
                let hole = &classified.loops_ccw[j];
                let (ha, hc) = polygon_centroid(hole);
                holes_ccw.push(hole.clone());
                hole_a_sum += ha;
                hole_w_sum += hc * ha;
            }
        }
        let net_area = (outer_a - hole_a_sum).max(0.0);
        let centroid = if net_area > 1e-6 { (outer_c * outer_a - hole_w_sum) / net_area } else { outer_c };
        regions.push(SketchRegion {
            index: i as u32,
            outer_ccw: outer.clone(),
            holes_ccw,
            area_mm2: net_area,
            centroid_uv: centroid,
        });
    }
    (classified, regions)
}

/// Turns sampled curve segments into a planar graph: one id per vertex (welded at
/// `WELD_TOL_MM`), a shared vertex at every crossing, and a split wherever a vertex lies
/// within `SNAP_TOL_MM` of a segment (the vertex is moved onto it, so every segment that
/// references the vertex follows).
/// Polylines stay connected because segments only reference vertex ids. Welding moves
/// crossing points slightly, which can create new crossings near triple points, so the
/// split passes repeat until nothing changes (at most `ARRANGEMENT_ROUNDS`).
fn planar_arrangement(raw_segs: &[(DVec2, DVec2)]) -> (Vec<DVec2>, Vec<(usize, usize)>) {
    let mut pts: Vec<DVec2> = Vec::new();
    let add_v = |pt: DVec2, pts: &mut Vec<DVec2>| -> usize {
        pts.iter().position(|&q| (q - pt).length_squared() <= WELD_TOL_MM * WELD_TOL_MM)
            .unwrap_or_else(|| { let idx = pts.len(); pts.push(pt); idx })
    };
    let mut segs: Vec<(usize, usize)> = Vec::with_capacity(raw_segs.len());
    let mut seen = HashSet::new();
    for &(p1, p2) in raw_segs {
        let (a, b) = (add_v(p1, &mut pts), add_v(p2, &mut pts));
        if a != b && seen.insert((a.min(b), a.max(b))) { segs.push((a, b)); }
    }

    for _ in 0..ARRANGEMENT_ROUNDS {
        let mut splits: Vec<Vec<(f64, usize)>> = vec![Vec::new(); segs.len()];
        // 1. Interior crossings get a shared vertex on both segments.
        for i in 0..segs.len() {
            let (p1, p2) = (pts[segs[i].0], pts[segs[i].1]);
            let v1 = p2 - p1;
            let eps_t = (1e-3 / v1.length()).clamp(1e-5, 0.02);
            for j in (i + 1)..segs.len() {
                let (p3, p4) = (pts[segs[j].0], pts[segs[j].1]);
                let v2 = p4 - p3;
                let eps_u = (1e-3 / v2.length()).clamp(1e-5, 0.02);
                let denom = v1.perp_dot(v2);
                if denom.abs() <= 1e-9 { continue; }
                let t = (p3 - p1).perp_dot(v2) / denom;
                let u = (p3 - p1).perp_dot(v1) / denom;
                if t > eps_t && t < 1.0 - eps_t && u > eps_u && u < 1.0 - eps_u {
                    let vid = add_v(p1 + v1 * t, &mut pts);
                    splits[i].push((t, vid));
                    splits[j].push((u, vid));
                }
            }
        }
        // 2. T-junctions: a vertex near a segment's interior is moved onto it and splits it.
        for (i, &(a, b)) in segs.iter().enumerate() {
            let (p1, p2) = (pts[a], pts[b]);
            let v1 = p2 - p1;
            let l1_sq = v1.length_squared();
            for vid in 0..pts.len() {
                if vid == a || vid == b || splits[i].iter().any(|&(_, s)| s == vid) { continue; }
                let t = (pts[vid] - p1).dot(v1) / l1_sq;
                let proj = p1 + v1 * t;
                if t > 1e-4 && t < 1.0 - 1e-4 && (pts[vid] - proj).length_squared() <= SNAP_TOL_MM * SNAP_TOL_MM {
                    splits[i].push((t, vid));
                    pts[vid] = proj;
                }
            }
        }

        let mut next: Vec<(usize, usize)> = Vec::with_capacity(segs.len());
        seen.clear();
        for (i, &(a, b)) in segs.iter().enumerate() {
            let mut ts = std::mem::take(&mut splits[i]);
            ts.sort_by(|x, y| x.0.total_cmp(&y.0));
            let mut prev = a;
            for vid in ts.into_iter().map(|(_, v)| v).chain(std::iter::once(b)) {
                if vid != prev {
                    if seen.insert((prev.min(vid), prev.max(vid))) { next.push((prev, vid)); }
                    prev = vid;
                }
            }
        }
        let done = next == segs;
        segs = next;
        if done { break; }
    }
    (pts, segs)
}

pub fn pick_sketch_region(regions: &[SketchRegion], uv: DVec2) -> Option<u32> {
    regions.iter()
        .filter(|r| point_in_polygon(uv, &r.outer_ccw) && !r.holes_ccw.iter().any(|h| point_in_polygon(uv, h)))
        .min_by(|a, b| a.area_mm2.total_cmp(&b.area_mm2)).map(|r| r.index)
}

/// `SketchRegion::holes_ccw` lists the child faces, so overlapping circles inside a region
/// give several holes that share edges. Bridging those one by one yields a self-touching
/// polygon whose ear clipping fills parts of the holes. Shared edges appear once in
/// each direction; cancelling them leaves the union outline, traced CCW. At a vertex with
/// several outgoing edges (holes touching at a point) the sharpest left turn is taken, so
/// each touching lobe becomes its own loop.
fn merge_touching_holes(holes: &[Vec<DVec2>]) -> Vec<Vec<DVec2>> {
    let key = |p: DVec2| (p.x.to_bits(), p.y.to_bits());
    let mut edges: Vec<(DVec2, DVec2)> = Vec::new();
    for h in holes {
        for i in 0..h.len() {
            edges.push((h[i], h[(i + 1) % h.len()]));
        }
    }
    let mut count: HashMap<((u64, u64), (u64, u64)), i32> = HashMap::new();
    for &(a, b) in &edges {
        *count.entry((key(a), key(b))).or_default() += 1;
    }
    let shared = |a: DVec2, b: DVec2| count.get(&(key(b), key(a))).copied().unwrap_or(0) > 0;
    if !edges.iter().any(|&(a, b)| shared(a, b)) {
        return holes.to_vec();
    }
    let kept: Vec<(DVec2, DVec2)> = edges.iter().copied().filter(|&(a, b)| !shared(a, b)).collect();
    let mut outgoing: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for (i, &(a, _)) in kept.iter().enumerate() {
        outgoing.entry(key(a)).or_default().push(i);
    }
    let mut used = vec![false; kept.len()];
    let mut loops = Vec::new();
    for start in 0..kept.len() {
        if used[start] { continue; }
        let mut lp = Vec::new();
        let mut cur = start;
        while !used[cur] {
            used[cur] = true;
            let (a, b) = kept[cur];
            lp.push(a);
            let d_in = b - a;
            let next = outgoing.get(&key(b)).and_then(|outs| {
                outs.iter().copied().filter(|&e| !used[e]).max_by(|&e1, &e2| {
                    let turn = |e: usize| {
                        let d = kept[e].1 - kept[e].0;
                        d_in.perp_dot(d).atan2(d_in.dot(d))
                    };
                    turn(e1).total_cmp(&turn(e2))
                })
            });
            match next {
                Some(e) => cur = e,
                None => break,
            }
        }
        let lp = remove_adjacent_duplicates(&lp);
        if lp.len() >= 3 && signed_polygon_area(&lp) > MIN_FACE_AREA_MM2 {
            loops.push(lp);
        }
    }
    loops
}

pub fn triangulate_region(region: &SketchRegion) -> Vec<[DVec2; 3]> {
    if region.holes_ccw.is_empty() {
        return triangulate_ccw_polygon(&region.outer_ccw);
    }
    let mut cur_outer = region.outer_ccw.clone();

    // 1. Sort holes descending by their maximum X coordinate (Eberly / Earcut Algorithm)
    let mut sorted_holes = merge_touching_holes(&region.holes_ccw);
    sorted_holes.sort_by(|h1, h2| {
        let max_x1 = h1.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
        let max_x2 = h2.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
        max_x2.total_cmp(&max_x1)
    });

    for (hole_idx, hole) in sorted_holes.iter().enumerate() {
        if hole.len() < 3 { continue; }
        let mut hole_cw = hole.clone();
        hole_cw.reverse();

        let other_holes: Vec<Vec<DVec2>> = sorted_holes.iter().enumerate()
            .filter(|(idx, _)| *idx != hole_idx)
            .map(|(_, h)| h.clone())
            .collect();

        // Find rightmost vertex M of hole_cw
        let mut max_hi = 0;
        let mut max_hx = f64::NEG_INFINITY;
        for (hi, &hp) in hole_cw.iter().enumerate() {
            if hp.x > max_hx {
                max_hx = hp.x;
                max_hi = hi;
            }
        }

        // Try from rightmost vertex M first
        let mut best = None;
        let mut min_d2 = f64::INFINITY;
        let hp_max = hole_cw[max_hi];
        for (oi, &op) in cur_outer.iter().enumerate() {
            let d2 = (op - hp_max).length_squared();
            if d2 < min_d2 && bridge_valid_with_all_holes(op, hp_max, &cur_outer, &hole_cw, &other_holes, &region.outer_ccw) {
                min_d2 = d2;
                best = Some((oi, max_hi));
            }
        }

        // Fallback: search all (oi, hi) pairs if no bridge from M was valid
        if best.is_none() {
            for (oi, &op) in cur_outer.iter().enumerate() {
                for (hi, &hp) in hole_cw.iter().enumerate() {
                    let d2 = (op - hp).length_squared();
                    if d2 < min_d2 && bridge_valid_with_all_holes(op, hp, &cur_outer, &hole_cw, &other_holes, &region.outer_ccw) {
                        min_d2 = d2;
                        best = Some((oi, hi));
                    }
                }
            }
        }

        if let Some((oi, hi)) = best {
            let mut bridged = Vec::with_capacity(cur_outer.len() + hole_cw.len() + 2);
            bridged.extend_from_slice(&cur_outer[..=oi]);
            for k in 0..hole_cw.len() {
                bridged.push(hole_cw[(hi + k) % hole_cw.len()]);
            }
            bridged.extend([hole_cw[hi], cur_outer[oi]]);
            if oi + 1 < cur_outer.len() {
                bridged.extend_from_slice(&cur_outer[oi + 1..]);
            }
            cur_outer = bridged;
        }
    }
    triangulate_ccw_polygon(&cur_outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fit_exact_wire_full_circle() {
        let pts = vec![DVec2::ZERO];
        let curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 15.0 }];
        let (_, regions) = extract_sketch_regions_filtered(&pts, &curves, &[]);
        assert_eq!(regions.len(), 1);
        let wire = fit_exact_wire_loop(&regions[0].outer_ccw, false, &pts, &curves, &[]);
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0], ExactWireSeg2D::FullCircle { center: DVec2::ZERO, radius: 15.0, cw: false });
    }

    #[test]
    fn test_fit_exact_wire_arc_and_line() {
        // D-profile: flat line from (0, -10) to (0, 10), and semicircle arc from (0, 10) to (0, -10)
        let pts = vec![DVec2::new(0.0, -10.0), DVec2::new(0.0, 10.0), DVec2::ZERO];
        let curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Arc { id: 2, center_idx: 2, start_idx: 1, end_idx: 0, ccw: false },
        ];
        let (_, regions) = extract_sketch_regions_filtered(&pts, &curves, &[]);
        assert_eq!(regions.len(), 1);
        let wire = fit_exact_wire_loop(&regions[0].outer_ccw, false, &pts, &curves, &[]);
        let has_arc = wire.iter().any(|s| matches!(s, ExactWireSeg2D::Arc { .. }));
        let has_line = wire.iter().any(|s| matches!(s, ExactWireSeg2D::Line { .. }));
        assert!(has_arc, "Expected at least one Arc seg in D-profile");
        assert!(has_line, "Expected at least one Line seg in D-profile");
    }

    #[test]
    fn test_construction_lines_ignored_by_regions() {
        let pts = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(20.0, 0.0),
            DVec2::new(20.0, 20.0),
            DVec2::new(0.0, 20.0),
            DVec2::new(10.0, 0.0),
            DVec2::new(10.0, 20.0),
        ];
        let curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
            SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
            SketchCurve::Line { id: 5, start_idx: 4, end_idx: 5 }, // construction curve cutting in half
        ];

        // Filtered with construction line ignored
        let (_, regions_filtered) = extract_sketch_regions_filtered(&pts, &curves, &[5]);
        assert_eq!(regions_filtered.len(), 1, "Construction curve should be ignored, yielding 1 region");
        assert!((regions_filtered[0].area_mm2 - 400.0).abs() < 1.0);

        // Not filtered
        let (_, regions_all) = extract_sketch_regions_filtered(&pts, &curves, &[]);
        assert_eq!(regions_all.len(), 2, "Without filtering, region should be split into 2");
    }

    #[test]
    fn test_square_with_tangent_circle_extracts_corner_loops() {
        // Square 20x20 with circle centered at (10, 10) of radius 10 (tangent to all 4 edges)
        let pts = vec![
            DVec2::new(0.0, 0.0),   // 0
            DVec2::new(20.0, 0.0),  // 1
            DVec2::new(20.0, 20.0), // 2
            DVec2::new(0.0, 20.0),  // 3
            DVec2::new(10.0, 10.0), // 4 (circle center)
        ];
        let curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
            SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
            SketchCurve::Circle { id: 5, center_idx: 4, radius_mm: 10.0 },
        ];

        let (classified, regions) = extract_sketch_regions(&pts, &curves);
        // Expect 5 regions: 4 corner loops and 1 central circle!
        assert_eq!(
            regions.len(),
            5,
            "Expected 5 regions (4 corners + 1 circle), got {}. Loops count: {}",
            regions.len(),
            classified.loops_ccw.len()
        );

        let total_area: f64 = regions.iter().map(|r| r.area_mm2).sum();
        assert!(
            (total_area - 400.0).abs() < 5.0,
            "Total area of 5 regions should be ~400 mm², got {}",
            total_area
        );

        // Triangulate all regions and verify no panics and valid area
        let mut tri_total_area = 0.0f64;
        for r in &regions {
            let tris = triangulate_region(r);
            assert!(!tris.is_empty(), "Region {} should have triangles", r.index);
            for t in tris {
                let a = 0.5 * ((t[1].x - t[0].x) * (t[2].y - t[0].y) - (t[2].x - t[0].x) * (t[1].y - t[0].y)).abs();
                tri_total_area += a;
            }
        }
        assert!(
            (tri_total_area - 400.0).abs() < 5.0,
            "Sum of triangle areas should match ~400 mm², got {}",
            tri_total_area
        );
    }

    #[test]
    fn test_multi_hole_plate_triangulation_without_corner_to_hole_artifacts() {
        // Outer plate 100x50 with two square holes
        let outer_ccw = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(100.0, 0.0),
            DVec2::new(100.0, 50.0),
            DVec2::new(0.0, 50.0),
        ];
        // Hole 1: 10x10 square at [20, 20] to [30, 30]
        let hole1_ccw = vec![
            DVec2::new(20.0, 20.0),
            DVec2::new(30.0, 20.0),
            DVec2::new(30.0, 30.0),
            DVec2::new(20.0, 30.0),
        ];
        // Hole 2: 10x10 square at [70, 20] to [80, 30]
        let hole2_ccw = vec![
            DVec2::new(70.0, 20.0),
            DVec2::new(80.0, 20.0),
            DVec2::new(80.0, 30.0),
            DVec2::new(70.0, 30.0),
        ];

        let region = SketchRegion {
            index: 0,
            outer_ccw,
            holes_ccw: vec![hole1_ccw, hole2_ccw],
            area_mm2: 5000.0 - 200.0,
            centroid_uv: DVec2::new(50.0, 25.0),
        };

        let tris = triangulate_region(&region);
        assert!(!tris.is_empty(), "Triangulation should succeed");

        let mut tri_area = 0.0f64;
        for t in &tris {
            let a = 0.5 * ((t[1].x - t[0].x) * (t[2].y - t[0].y) - (t[2].x - t[0].x) * (t[1].y - t[0].y)).abs();
            tri_area += a;
            // Verify all triangle vertices are within outer bounds
            for p in t {
                assert!(p.x >= -1e-4 && p.x <= 100.0 + 1e-4);
                assert!(p.y >= -1e-4 && p.y <= 50.0 + 1e-4);
            }
        }

        assert!(
            (tri_area - 4800.0).abs() < 1e-2,
            "Total triangle area should be 4800.0, got {}",
            tri_area
        );
    }
}
